//! Shared aggregate layout for the managed data surface (5C native,
//! 5D2a wasm).
//!
//! Struct payloads follow the v1 `struct_layout` rule: fields in
//! declaration order with native alignment from offset 0. Enum payloads
//! are rewrite-defined (v1 predates enums): a variant-ordinal tag at
//! offset 0 (stored as `I64` on native, as `I32` on wasm — bytes 4..8
//! are padding either way), then the variant's fields laid out from
//! offset 8. List payloads are runtime-managed (`LppList`); the
//! backend normally only holds the pointer. Optimized integer indexing
//! also uses the hosted list layout below.

use std::collections::BTreeMap;

use lpp_mir::{MirAggregate, MirAggregateId, MirAggregateKind, MirFieldId, MirProgram};
use lpp_types::{TypeId, TypeInterner};

/// The hosted x86-64 list layout used by checked native integer indexing.
/// Keep these offsets in sync with the hosted Rust and C runtimes. The
/// freestanding and WASI runtimes use different ownership layouts.
pub mod hosted_list {
    use crate::{CodegenOptions, OptLevel, Target};

    pub const DATA: i32 = 0;
    pub const LEN: i32 = 8;
    pub const CAP: i32 = 16;
    pub const RETAIN: i32 = 24;
    pub const DROP: i32 = 32;
    /// The ARC flags word sits immediately before the list payload.
    pub const FLAGS: i32 = -4;
    pub const COLLECTIBLE: i32 = 1;

    pub fn inline_int_indexing(options: &CodegenOptions<'_>) -> bool {
        options.hosted_runtime_abi
            && cfg!(target_os = "linux")
            && options.target == Target::X86_64
            && matches!(
                options.opt_level,
                OptLevel::O2 | OptLevel::O3 | OptLevel::O4
            )
    }
}

/// One field slot: its field, payload offset, and value type.
#[derive(Debug, Clone, Copy)]
pub struct FieldSlot {
    pub field: MirFieldId,
    pub offset: u32,
    pub ty: TypeId,
}

/// The resolved layout of one nominal aggregate.
#[derive(Debug, Clone)]
pub struct AggregateLayout {
    pub kind: MirAggregateKind,
    /// The payload allocation size; runtime-side ARC metadata adds a 16-byte
    /// common header and an optional 8-byte destructor prefix.
    pub total_size: u32,
    /// Struct fields, in declaration order (offsets from 0).
    pub struct_fields: Vec<FieldSlot>,
    /// Enum variant fields indexed by variant ordinal (offsets from
    /// 8). The tag itself occupies bytes 0..8.
    pub variant_fields: Vec<Vec<FieldSlot>>,
}

const ENUM_TAG_OFFSET: u32 = 8;

#[must_use]
pub fn type_size_align(types: &TypeInterner, ty: TypeId) -> (u32, u32) {
    match types.kind(ty) {
        lpp_types::TypeKind::Primitive(
            lpp_types::PrimitiveType::Int
            | lpp_types::PrimitiveType::Float
            | lpp_types::PrimitiveType::String
            | lpp_types::PrimitiveType::U64
            | lpp_types::PrimitiveType::USize
            | lpp_types::PrimitiveType::ISize
            | lpp_types::PrimitiveType::RawPtr,
        )
        | lpp_types::TypeKind::Ptr(_)
        | lpp_types::TypeKind::Function { .. }
        | lpp_types::TypeKind::List(_)
        | lpp_types::TypeKind::Task(_)
        | lpp_types::TypeKind::Map { .. }
        | lpp_types::TypeKind::Nominal { .. } => (8, 8),
        lpp_types::TypeKind::Slice(_)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::StrSlice) => (16, 8),
        lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::VectorI64x2) => (16, 16),
        lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::Void) => (0, 1),
        lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::Bool)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::U8)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::I8) => (1, 1),
        lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::U16)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::I16) => (2, 2),
        lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::Char)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::U32)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::I32)
        | lpp_types::TypeKind::Primitive(lpp_types::PrimitiveType::F32) => (4, 4),
        lpp_types::TypeKind::Tuple(elements) => {
            // A tuple is a flat record of its elements: each is aligned to its
            // own alignment and laid out in declaration order, and the whole is
            // rounded up to the widest element alignment. This mirrors
            // `field_layouts` so a tuple nested in a struct/enum payload has a
            // well-defined size instead of tripping the unreachable below.
            let mut offset = 0u32;
            let mut aggregate_align = 1u32;
            for &element in types.list(elements) {
                let (size, align) = type_size_align(types, element);
                offset = align_up(offset, align);
                offset += size;
                aggregate_align = aggregate_align.max(align);
            }
            (align_up(offset, aggregate_align), aggregate_align)
        }
        _ => (8, 8),
    }
}

/// Evaluate `(size, align)` of a value/aggregate type for `size_of[T]()` / `align_of[T]()`.
/// For nominals present in `program`, returns the aggregate's physical record size and
/// effective alignment (honoring `@packed` and `@align(N)`).
#[must_use]
pub fn static_type_size_align(
    program: &MirProgram,
    types: &TypeInterner,
    ty: TypeId,
) -> (u32, u32) {
    if matches!(types.kind(ty), lpp_types::TypeKind::Nominal { .. })
        && let Some((agg_id, _)) = program.aggregates().find(|(_, agg)| agg.ty == ty)
    {
        let layout = aggregate_layout(program, types, agg_id);
        let attrs = program.aggregate_attrs(agg_id);
        let base_align = if attrs.packed { 1 } else { 8 };
        let align = attrs.align.map_or(base_align, |a| a.max(1));
        return (layout.total_size, align);
    }
    type_size_align(types, ty)
}

fn align_up(value: u32, align: u32) -> u32 {
    (value + align - 1) & !(align - 1)
}

/// The layout of a structural tuple type: `(offset, element_type)` for each
/// element (a flat record from offset 0, the same rule as struct payloads) plus
/// the total allocation size. Returns `None` when `ty` is not a tuple.
#[must_use]
pub fn tuple_layout(types: &TypeInterner, ty: TypeId) -> Option<(Vec<(u32, TypeId)>, u32)> {
    let lpp_types::TypeKind::Tuple(elements) = types.kind(ty) else {
        return None;
    };
    let mut offset = 0u32;
    let mut aggregate_align = 1u32;
    let mut slots = Vec::new();
    for &element in types.list(elements) {
        let (size, align) = type_size_align(types, element);
        offset = align_up(offset, align);
        slots.push((offset, element));
        offset += size;
        aggregate_align = aggregate_align.max(align);
    }
    Some((slots, align_up(offset, aggregate_align)))
}

fn field_layouts_with_options(
    types: &TypeInterner,
    fields: &[(MirFieldId, TypeId)],
    start: u32,
    packed: bool,
    min_align: Option<u32>,
) -> (Vec<FieldSlot>, u32) {
    let mut offset = start;
    // A payload that starts at 0 aligns to 1 (the v1 rule); an offset
    // payload (enum fields) is 8-aligned.
    let mut aggregate_align = if packed || start == 0 { 1 } else { 8 };
    if let Some(forced) = min_align {
        aggregate_align = aggregate_align.max(forced.max(1));
    }
    let mut slots = Vec::with_capacity(fields.len());
    for &(field, ty) in fields {
        let (size, natural_align) = type_size_align(types, ty);
        let align = if packed { 1 } else { natural_align };
        offset = align_up(offset, align);
        slots.push(FieldSlot { field, offset, ty });
        offset += size;
        if !packed {
            aggregate_align = aggregate_align.max(align);
        }
    }
    (slots, align_up(offset, aggregate_align))
}

fn field_layouts(
    types: &TypeInterner,
    fields: &[(MirFieldId, TypeId)],
    start: u32,
) -> (Vec<FieldSlot>, u32) {
    field_layouts_with_options(types, fields, start, false, None)
}

/// The layout of `aggregate` (struct or enum), from the program's own
/// field and variant descriptors.
pub fn aggregate_layout(
    program: &MirProgram,
    types: &TypeInterner,
    aggregate: MirAggregateId,
) -> AggregateLayout {
    let descriptor: &MirAggregate = program
        .aggregate(aggregate)
        .expect("validated MIR retains every aggregate");
    let kind = descriptor.kind;
    match kind {
        MirAggregateKind::Struct => {
            let fields = program.aggregate_fields(descriptor);
            let attrs = program.aggregate_attrs(aggregate);
            let tys: Vec<(MirFieldId, TypeId)> = fields
                .iter()
                .map(|&field| {
                    let field_descriptor = program
                        .field(field)
                        .expect("validated MIR retains every field");
                    (field, field_descriptor.ty)
                })
                .collect();
            let (slots, total) =
                field_layouts_with_options(types, &tys, 0, attrs.packed, attrs.align);
            AggregateLayout {
                kind,
                total_size: total,
                struct_fields: slots,
                variant_fields: Vec::new(),
            }
        }
        MirAggregateKind::Enum => {
            let variants = program.aggregate_variants(descriptor);
            let variant_count = variants.len();
            let mut variant_slots: Vec<Vec<FieldSlot>> = vec![Vec::new(); variant_count];
            let mut total = ENUM_TAG_OFFSET;
            for &variant_id in variants {
                let variant = program
                    .variant(variant_id)
                    .expect("validated MIR retains every variant");
                let ordinal = variant.ordinal as usize;
                assert!(
                    ordinal < variant_count && variant_slots[ordinal].is_empty(),
                    "variant ordinals are dense and unique"
                );
                let fields = program.variant_fields(variant);
                let tys: Vec<(MirFieldId, TypeId)> = fields
                    .iter()
                    .map(|&field| {
                        let field_descriptor = program
                            .field(field)
                            .expect("validated MIR retains every field");
                        (field, field_descriptor.ty)
                    })
                    .collect();
                let (slots, variant_size) = field_layouts(types, &tys, ENUM_TAG_OFFSET);
                total = total.max(variant_size);
                variant_slots[ordinal] = slots;
            }
            AggregateLayout {
                kind,
                total_size: total,
                struct_fields: Vec::new(),
                variant_fields: variant_slots,
            }
        }
    }
}

/// Indexes used by place resolution: nominal type id to aggregate
/// instance, and per-variant field position by field id.
#[derive(Debug, Default, Clone)]
pub struct AggregateIndex {
    pub by_type: BTreeMap<TypeId, MirAggregateId>,
}

impl AggregateIndex {
    pub fn build(program: &MirProgram) -> Self {
        let mut by_type = BTreeMap::new();
        for (id, aggregate) in program.aggregates() {
            by_type.entry(aggregate.ty).or_insert(id);
        }
        Self { by_type }
    }

    pub fn aggregate_for(&self, ty: TypeId) -> Option<MirAggregateId> {
        self.by_type.get(&ty).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lpp_mir::MirFieldId;
    use lpp_types::{PrimitiveType, TypeInterner, TypeKind};

    fn types() -> TypeInterner {
        let mut interner = TypeInterner::new();
        interner
            .intern(TypeKind::Primitive(PrimitiveType::Int))
            .unwrap();
        interner
            .intern(TypeKind::Primitive(PrimitiveType::Float))
            .unwrap();
        interner
            .intern(TypeKind::Primitive(PrimitiveType::Bool))
            .unwrap();
        interner
            .intern(TypeKind::Primitive(PrimitiveType::Char))
            .unwrap();
        interner
    }

    #[test]
    fn scalar_size_align_matches_the_machine_abi() {
        let mut t = types();
        let int = t.intern(TypeKind::Primitive(PrimitiveType::Int)).unwrap();
        let f64 = t.intern(TypeKind::Primitive(PrimitiveType::Float)).unwrap();
        let bool = t.intern(TypeKind::Primitive(PrimitiveType::Bool)).unwrap();
        let char = t.intern(TypeKind::Primitive(PrimitiveType::Char)).unwrap();
        assert_eq!(type_size_align(&t, int), (8, 8));
        assert_eq!(type_size_align(&t, f64), (8, 8));
        assert_eq!(type_size_align(&t, bool), (1, 1));
        assert_eq!(type_size_align(&t, char), (4, 4));
    }

    #[test]
    fn mixed_width_layout_respects_alignment() {
        let mut t = types();
        let bool = t.intern(TypeKind::Primitive(PrimitiveType::Bool)).unwrap();
        let int = t.intern(TypeKind::Primitive(PrimitiveType::Int)).unwrap();
        let char = t.intern(TypeKind::Primitive(PrimitiveType::Char)).unwrap();
        // [Bool, Bool, Char, Int] from 0: 0, 1, 4, 8; size 16.
        let fields = vec![
            (MirFieldId::from_raw(0), bool),
            (MirFieldId::from_raw(1), bool),
            (MirFieldId::from_raw(2), char),
            (MirFieldId::from_raw(3), int),
        ];
        let (slots, total) = field_layouts(&t, &fields, 0);
        assert_eq!(
            slots.iter().map(|s| s.offset).collect::<Vec<_>>(),
            vec![0, 1, 4, 8]
        );
        assert_eq!(total, 16);
        // The enum form starts at 8 and is 8-aligned: 8, 9, 12, 16; size 24.
        let (slots, total) = field_layouts(&t, &fields, ENUM_TAG_OFFSET);
        assert_eq!(
            slots.iter().map(|s| s.offset).collect::<Vec<_>>(),
            vec![8, 9, 12, 16]
        );
        assert_eq!(total, 24);
    }
}
