//! Shared ownership-driven lowering analysis for native codegen backends.
//!
//! Bridges `lpp_ownership`'s `Frame` vs `Owned` vs `Shared` classification
//! into concrete Cranelift and LLVM lowering choices:
//! - Non-escaping `Frame` POD structs/tuples -> stack slots (`StackSlot` / `alloca`).
//! - Escaping `Owned` POD structs/tuples -> destructor-free ARC headers
//!   (`lpp_arc_alloc_with_destructor(size, null)`).
//! - `Shared` types -> collectible cycle-tracked heap allocations.

use std::collections::{BTreeMap, BTreeSet};

use lpp_mir::{
    InstructionKind, MirAggregateKind, MirFunction, MirFunctionId, MirLocalId, MirLocalKind,
    MirProgram, Operand, PlaceProjection, Rvalue, Terminator,
};
use lpp_ownership::compute_ownership_plan;
use lpp_types::{PrimitiveType, TypeId, TypeInterner, TypeKind};

use crate::layout::{AggregateLayout, aggregate_layout, tuple_layout};

/// Summary of ownership-driven lowering decisions shared by native backends.
#[derive(Debug, Clone, Default)]
pub struct OwnershipLoweringPlan {
    /// Cycle-member types requiring runtime cycle collection registration.
    pub shared_types: BTreeSet<TypeId>,
    /// Non-escaping POD struct/tuple locals eligible for stack allocation,
    /// mapped to their minimum byte size (`>= 8`).
    pub stack_locals: BTreeMap<(MirFunctionId, MirLocalId), u32>,
}

/// Returns `true` when `ty` is represented as an ARC-managed heap pointer in native ABIs.
#[must_use]
pub fn is_managed_value(types: &TypeInterner, ty: TypeId) -> bool {
    matches!(
        types.kind(ty),
        TypeKind::Primitive(PrimitiveType::String)
            | TypeKind::List(_)
            | TypeKind::Nominal { .. }
            | TypeKind::Task(_)
            | TypeKind::Function { .. }
            | TypeKind::Tuple(_)
    )
}

/// Returns `true` when an aggregate layout contains zero ARC-managed fields.
#[must_use]
pub fn is_pod_aggregate(layout: &AggregateLayout, types: &TypeInterner) -> bool {
    match layout.kind {
        MirAggregateKind::Struct => layout
            .struct_fields
            .iter()
            .all(|slot| !is_managed_value(types, slot.ty)),
        MirAggregateKind::Enum => layout
            .variant_fields
            .iter()
            .flatten()
            .all(|slot| !is_managed_value(types, slot.ty)),
    }
}

/// Returns `true` when a tuple type contains zero ARC-managed elements.
#[must_use]
pub fn is_pod_tuple(types: &TypeInterner, ty: TypeId) -> bool {
    tuple_layout(types, ty).is_some_and(|(slots, _)| {
        slots
            .iter()
            .all(|(_, elem_ty)| !is_managed_value(types, *elem_ty))
    })
}

/// Computes `Shared` cycle types and stack-eligible `Frame` POD locals for a MIR program.
#[must_use]
pub fn build_ownership_lowering_plan(
    program: &MirProgram,
    types: &TypeInterner,
) -> OwnershipLoweringPlan {
    let Ok(ownership) = compute_ownership_plan(program, types) else {
        return OwnershipLoweringPlan::default();
    };
    let shared_types: BTreeSet<TypeId> = ownership.pinned_types().into_iter().collect();

    let mut aggregate_sizes: BTreeMap<TypeId, u32> = BTreeMap::new();
    for (agg_id, agg) in program.aggregates() {
        let layout = aggregate_layout(program, types, agg_id);
        if matches!(agg.kind, MirAggregateKind::Struct | MirAggregateKind::Enum)
            && is_pod_aggregate(&layout, types)
        {
            aggregate_sizes.insert(agg.ty, layout.total_size.max(8));
        }
    }

    let mut stack_locals: BTreeMap<(MirFunctionId, MirLocalId), u32> = BTreeMap::new();
    for arena in &ownership.arenas {
        let Some(function) = program.function(arena.function) else {
            continue;
        };
        let mut candidate_sizes: BTreeMap<MirLocalId, (TypeId, u32)> = BTreeMap::new();
        for &local in &arena.cells {
            let Some(descriptor) = program.local(local) else {
                continue;
            };
            if !matches!(
                descriptor.kind,
                MirLocalKind::User | MirLocalKind::Temporary
            ) || shared_types.contains(&descriptor.ty)
            {
                continue;
            }
            if let Some(byte_size) = pod_stack_size(types, &aggregate_sizes, descriptor.ty) {
                candidate_sizes.insert(local, (descriptor.ty, byte_size));
            }
        }
        if candidate_sizes.is_empty() {
            continue;
        }
        for local in select_stack_locals(program, function, &candidate_sizes) {
            let (_, byte_size) = candidate_sizes[&local];
            stack_locals.insert((arena.function, local), byte_size);
        }
    }

    OwnershipLoweringPlan {
        shared_types,
        stack_locals,
    }
}

fn pod_stack_size(
    types: &TypeInterner,
    pod_struct_sizes: &BTreeMap<TypeId, u32>,
    ty: TypeId,
) -> Option<u32> {
    match types.kind(ty) {
        TypeKind::Nominal { .. } => pod_struct_sizes.get(&ty).copied(),
        TypeKind::Tuple(_) if is_pod_tuple(types, ty) => {
            tuple_layout(types, ty).map(|(_, total_size)| total_size.max(8))
        }
        _ => None,
    }
}

fn operand_local(operand: &Operand) -> Option<MirLocalId> {
    match operand {
        Operand::Copy(id) => Some(*id),
        _ => None,
    }
}

fn operand_mentions_local(operand: &Operand, local: MirLocalId) -> bool {
    operand_local(operand) == Some(local)
}

fn place_escapes_or_reads_whole_local(
    program: &MirProgram,
    place_id: lpp_mir::MirPlaceId,
    local: MirLocalId,
) -> bool {
    let Some(place) = program.place(place_id) else {
        return true;
    };
    let projections = program.place_projections(place);
    if place.root == local && projections.is_empty() {
        return true;
    }
    projections.iter().any(|proj| match proj {
        PlaceProjection::ListIndex(index_op) => operand_mentions_local(index_op, local),
        PlaceProjection::Downcast(_)
        | PlaceProjection::Field(_)
        | PlaceProjection::TupleField(_) => false,
    })
}

fn collect_rvalue_operand_locals(program: &MirProgram, rvalue: &Rvalue, out: &mut Vec<MirLocalId>) {
    let push_op = |op: &Operand, dest: &mut Vec<MirLocalId>| {
        if let Some(id) = operand_local(op) {
            dest.push(id);
        }
    };
    match rvalue {
        Rvalue::Use(op)
        | Rvalue::Unary { operand: op, .. }
        | Rvalue::Cast { value: op, .. }
        | Rvalue::ListLen(op)
        | Rvalue::Await(op)
        | Rvalue::Spawn(op) => push_op(op, out),
        Rvalue::Binary { left, right, .. } => {
            push_op(left, out);
            push_op(right, out);
        }
        Rvalue::Load(place_id) => {
            if let Some(place) = program.place(*place_id) {
                let projections = program.place_projections(place);
                if projections.is_empty() {
                    out.push(place.root);
                }
                for proj in projections {
                    if let PlaceProjection::ListIndex(idx) = proj {
                        push_op(idx, out);
                    }
                }
            }
        }
        Rvalue::Tuple(ops)
        | Rvalue::List(ops)
        | Rvalue::ConstructStruct { fields: ops, .. }
        | Rvalue::ConstructVariant { fields: ops, .. }
        | Rvalue::ExternalCall { arguments: ops, .. }
        | Rvalue::Builtin { arguments: ops, .. }
        | Rvalue::Intrinsic { arguments: ops, .. }
        | Rvalue::MakeClosure { captures: ops, .. } => {
            for op in program.operands(*ops) {
                push_op(op, out);
            }
        }
        Rvalue::Call { callee, arguments } => {
            push_op(callee, out);
            for op in program.operands(*arguments) {
                push_op(op, out);
            }
        }
    }
}

/// Identifies candidate locals safe for stack allocation:
/// any non-escaping chain of POD struct/enum/tuple constructors (`ConstructStruct`,
/// `ConstructVariant`, `Tuple`) and same-typed `Use(Copy(src))` moves whose only
/// reads/writes are `Field` / `TupleField` / `Downcast` projections or `SwitchEnum`.
fn select_stack_locals(
    program: &MirProgram,
    function: &MirFunction,
    candidates: &BTreeMap<MirLocalId, (TypeId, u32)>,
) -> Vec<MirLocalId> {
    let mut rejected: BTreeSet<MirLocalId> = BTreeSet::new();
    let mut has_init: BTreeSet<MirLocalId> = BTreeSet::new();
    let mut copy_edges: Vec<(MirLocalId, MirLocalId)> = Vec::new();

    for &block_id in program.function_blocks(function) {
        let Some(block) = program.block(block_id) else {
            return Vec::new();
        };
        for &inst_id in program.block_instructions(block) {
            let Some(inst) = program.instruction(inst_id) else {
                return Vec::new();
            };
            match &inst.kind {
                InstructionKind::Assign { target, value } => {
                    let direct_construct = matches!(
                        value,
                        Rvalue::ConstructStruct { .. }
                            | Rvalue::ConstructVariant { .. }
                            | Rvalue::Tuple(_)
                    );
                    let copy_src = match value {
                        Rvalue::Use(Operand::Copy(src)) => Some(*src),
                        _ => None,
                    };

                    let valid_move_edge = copy_src.is_some_and(|src| {
                        src != *target
                            && candidates.contains_key(target)
                            && candidates
                                .get(&src)
                                .is_some_and(|(src_ty, _)| *src_ty == candidates[target].0)
                    });

                    if candidates.contains_key(target) {
                        if direct_construct {
                            has_init.insert(*target);
                        } else if let Some(src) = copy_src
                            && valid_move_edge
                        {
                            has_init.insert(*target);
                            copy_edges.push((src, *target));
                        } else {
                            rejected.insert(*target);
                        }
                    }

                    if !valid_move_edge {
                        let mut mentions = Vec::new();
                        collect_rvalue_operand_locals(program, value, &mut mentions);
                        for m in mentions {
                            if candidates.contains_key(&m) {
                                rejected.insert(m);
                            }
                        }
                    }

                    if let Rvalue::Load(place_id) = value
                        && let Some(place) = program.place(*place_id)
                        && candidates.contains_key(&place.root)
                        && program.place_projections(place).is_empty()
                    {
                        rejected.insert(place.root);
                    }
                }
                InstructionKind::Store { place, value } => {
                    if let Some(id) = operand_local(value)
                        && candidates.contains_key(&id)
                    {
                        rejected.insert(id);
                    }
                    if program.place(*place).is_some() {
                        for &cand in candidates.keys() {
                            if place_escapes_or_reads_whole_local(program, *place, cand) {
                                rejected.insert(cand);
                            }
                        }
                    }
                }
            }
        }
        let term_op = match &block.terminator {
            Terminator::Branch { condition, .. } => Some(condition),
            Terminator::Return(Some(op)) => Some(op),
            // `SwitchEnum` only reads the tag word from the pointer; it never leaks it.
            Terminator::SwitchEnum { .. }
            | Terminator::Goto(_)
            | Terminator::Return(None)
            | Terminator::Unreachable => None,
        };
        if let Some(op) = term_op
            && let Some(id) = operand_local(op)
            && candidates.contains_key(&id)
        {
            rejected.insert(id);
        }
    }

    // Any candidate never initialized by a direct constructor or candidate copy cannot live on stack.
    for &local in candidates.keys() {
        if !has_init.contains(&local) {
            rejected.insert(local);
        }
    }

    // Propagate rejection bidirectionally along `target = Use(Copy(src))` move edges so that
    // stack-allocated buffers never alias or flow into heap-allocated locals or vice versa.
    loop {
        let mut changed = false;
        for &(src, dst) in &copy_edges {
            let src_bad = rejected.contains(&src);
            let dst_bad = rejected.contains(&dst);
            if src_bad && !dst_bad {
                rejected.insert(dst);
                changed = true;
            } else if dst_bad && !src_bad {
                rejected.insert(src);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    candidates
        .keys()
        .copied()
        .filter(|local| !rejected.contains(local))
        .collect()
}

/// A returned local already owns one reference that exit cleanup would
/// release. Transfer it to the caller instead. Captures borrow their
/// environment's reference, and collectible slots keep the normal release
/// path so possible roots are still buffered.
pub fn transferable_return(
    program: &MirProgram,
    function: &MirFunction,
    operand: Option<Operand>,
    shared_types: &BTreeSet<TypeId>,
) -> Option<MirLocalId> {
    let Operand::Copy(local) = operand? else {
        return None;
    };
    let desc = program.local(local)?;
    (desc.kind != MirLocalKind::Capture
        && desc.ty == function.return_type
        && !shared_types.contains(&desc.ty))
    .then_some(local)
}
