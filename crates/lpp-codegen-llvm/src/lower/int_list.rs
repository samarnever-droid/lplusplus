//! Checked List[Int] access against the hosted runtime ABI.

use std::fmt::Write as _;

use lpp_codegen_api::layout::hosted_list;
use lpp_mir::MirProgram;
use lpp_types::{PrimitiveType, TypeId, TypeKind};

use super::function::FnCtx;
use super::plan::Plan;
use super::{IMP_LIST_GET, IMP_LIST_PUSH, IMP_LIST_SET};

const GET: &str = "__lpp_checked_int_list_get";
const PUSH: &str = "__lpp_checked_int_list_push";
const SET: &str = "__lpp_checked_int_list_set";

impl FnCtx<'_> {
    pub(super) fn scalar_list_get(&self, element: TypeId) -> &'static str {
        if self.plan.inline_int_lists
            && matches!(
                self.types.kind(element),
                TypeKind::Primitive(PrimitiveType::Int)
            )
        {
            GET
        } else {
            IMP_LIST_GET
        }
    }

    pub(super) fn scalar_list_push(&self, element: TypeId) -> &'static str {
        if self.plan.inline_int_lists
            && matches!(
                self.types.kind(element),
                TypeKind::Primitive(PrimitiveType::Int)
            )
        {
            PUSH
        } else {
            IMP_LIST_PUSH
        }
    }

    pub(super) fn scalar_list_set(&self, element: TypeId) -> &'static str {
        if self.plan.inline_int_lists
            && matches!(
                self.types.kind(element),
                TypeKind::Primitive(PrimitiveType::Int)
            )
        {
            SET
        } else {
            IMP_LIST_SET
        }
    }
}

pub(super) fn names_available(plan: &Plan, program: &MirProgram) -> bool {
    let reserved = |name: &str| matches!(name, GET | SET | PUSH);
    !plan.export_names.values().any(|name| reserved(name))
        && !plan.external_functions.iter().any(|&id| {
            program
                .external_function(id)
                .is_some_and(|function| reserved(&function.name))
        })
}

pub(super) fn emit_helpers(out: &mut String, plan: &Plan) {
    if !plan.inline_int_lists {
        return;
    }
    let (len, retain, drop, flags, collectible) = (
        hosted_list::LEN,
        hosted_list::RETAIN,
        hosted_list::DROP,
        hosted_list::FLAGS,
        hosted_list::COLLECTIBLE,
    );
    for (name, fallback, store) in [
        (GET, IMP_LIST_GET, false),
        (SET, IMP_LIST_SET, true),
        (PUSH, IMP_LIST_PUSH, true),
    ] {
        if !plan.imports.contains_key(fallback) {
            continue;
        }
        let push = name == PUSH;
        let index_arg = if push { "" } else { ", i64 %index" };
        let (result, arg, next) = if store {
            ("void", ", i64 %value", "ownership")
        } else {
            ("i64", "", "access")
        };
        // Keep the runtime fallback for diagnostics. Length is nonnegative
        // by the list ABI, so unsigned comparison also rejects negative indices.
        let _ = writeln!(
            out,
            "define internal {result} @{name}(ptr %list{index_arg}{arg}) alwaysinline {{
entry:
  %is_null = icmp eq ptr %list, null
  br i1 %is_null, label %slow, label %bounds
bounds:
  %len_addr = getelementptr i8, ptr %list, i64 {len}
  %len = load i64, ptr %len_addr, align 8"
        );
        if push {
            let cap = hosted_list::CAP;
            let _ = writeln!(
                out,
                "  %cap_addr = getelementptr i8, ptr %list, i64 {cap}
  %cap = load i64, ptr %cap_addr, align 8
  %in_bounds = icmp ult i64 %len, %cap"
            );
        } else {
            let _ = writeln!(out, "  %in_bounds = icmp ult i64 %index, %len");
        }
        let index = if push { "%len" } else { "%index" };
        let _ = writeln!(out, "  br i1 %in_bounds, label %{next}, label %slow");
        if store {
            // A list arriving through native interop can carry callbacks.
            // Route any such list, or a collectible list, through the setter.
            let _ = writeln!(
                out,
                "ownership:
  %retain_addr = getelementptr i8, ptr %list, i64 {retain}
  %drop_addr = getelementptr i8, ptr %list, i64 {drop}
  %retain = load ptr, ptr %retain_addr, align 8
  %drop = load ptr, ptr %drop_addr, align 8
  %has_retain = icmp ne ptr %retain, null
  %has_drop = icmp ne ptr %drop, null
  %has_callbacks = or i1 %has_retain, %has_drop
  %flags_addr = getelementptr i8, ptr %list, i64 {flags}
  %flags = load atomic i32, ptr %flags_addr acquire, align 4
  %collectible_bit = and i32 %flags, {collectible}
  %is_collectible = icmp ne i32 %collectible_bit, 0
  %needs_runtime = or i1 %has_callbacks, %is_collectible
  br i1 %needs_runtime, label %slow, label %access"
            );
        }
        // Read the current backing buffer after checking length. A prior
        // aliasing mutation or resize can change either field.
        let data = hosted_list::DATA;
        let _ = writeln!(
            out,
            "access:
  %data_addr = getelementptr i8, ptr %list, i64 {data}
  %data = load ptr, ptr %data_addr, align 8
  %slot = getelementptr i64, ptr %data, i64 {index}"
        );
        if store {
            let _ = writeln!(out, "  store i64 %value, ptr %slot, align 8");
            if push {
                let _ = writeln!(
                    out,
                    "  %next_len = add i64 %len, 1
  store i64 %next_len, ptr %len_addr, align 8"
                );
            }
            let _ = writeln!(
                out,
                "  ret void
slow:
  call void @{fallback}(ptr %list{index_arg}, i64 %value) cold
  ret void
}}
"
            );
        } else {
            let _ = writeln!(
                out,
                "  %value = load i64, ptr %slot, align 8
  ret i64 %value
slow:
  %fallback = call i64 @{fallback}(ptr %list, i64 %index) cold
  ret i64 %fallback
}}
"
            );
        }
    }
}
