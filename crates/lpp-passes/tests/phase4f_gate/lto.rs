use super::*;

use std::collections::BTreeSet;

use lpp_passes::{run_optimization_with_lto, run_optimization_with_profile};

fn direct_call_count(program: &MirProgram) -> usize {
    program
        .instructions()
        .filter(|(_, instruction)| {
            matches!(
                instruction.kind,
                InstructionKind::Assign {
                    value: Rvalue::Call {
                        callee: Operand::Function(_),
                        ..
                    },
                    ..
                }
            )
        })
        .count()
}

#[test]
fn whole_program_lto_inlines_a_tiny_scalar_callee_without_changing_results() {
    let source = r#"
def plus_one(value: Int) -> Int:
    return value + 1

def main() -> Int:
    return plus_one(41)
"#;
    let (original, types) = executable(source);
    let entry = entry_function(&original);
    let before = run_legacy(&original, &types, entry);
    let before_calls = direct_call_count(&original);
    assert!(before_calls > 0, "the fixture must contain the direct call");

    let mut ordinary = original.clone();
    run_optimization(&mut ordinary, &types, OptimizationLevel::O2).unwrap();
    assert_eq!(direct_call_count(&ordinary), before_calls);

    let mut optimized = original.clone();
    run_optimization_with_lto(&mut optimized, &types, OptimizationLevel::O2, true).unwrap();
    assert_eq!(direct_call_count(&optimized), 0);
    assert!(verify_mir(&optimized, &types).is_empty());
    let after = run_legacy(&optimized, &types, entry);
    assert_eq!(after.value, before.value);
    assert_eq!(after.output, before.output);
    assert!(after.stats.steps < before.stats.steps);
}

#[test]
fn profile_guided_inlining_only_uses_the_hot_callee_set() {
    let source = r#"
def plus_one(value: Int) -> Int:
    return value + 1

def main() -> Int:
    return plus_one(41)
"#;
    let (original, types) = executable(source);
    let plus_one = original
        .functions()
        .next()
        .map(|(id, _)| id)
        .expect("fixture has a helper function");

    let mut cold = original.clone();
    run_optimization_with_profile(
        &mut cold,
        &types,
        OptimizationLevel::O2,
        false,
        BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(direct_call_count(&cold), direct_call_count(&original));

    let mut hot = original.clone();
    run_optimization_with_profile(
        &mut hot,
        &types,
        OptimizationLevel::O2,
        false,
        BTreeSet::from([plus_one]),
    )
    .unwrap();
    assert_eq!(direct_call_count(&hot), 0);
    assert!(verify_mir(&hot, &types).is_empty());
}

#[test]
fn inliner_keeps_calls_with_effects_or_non_scalar_values() {
    let source = r#"
def identity(value: Str) -> Str:
    return value

def main() -> Int:
    value := identity("kept")
    return 42
"#;
    let (original, types) = executable(source);
    let before_calls = direct_call_count(&original);
    assert!(before_calls > 0);

    let mut optimized = original.clone();
    run_optimization_with_lto(&mut optimized, &types, OptimizationLevel::O2, true).unwrap();
    assert_eq!(direct_call_count(&optimized), before_calls);
    assert!(verify_mir(&optimized, &types).is_empty());
}

#[test]
fn lto_inlines_multiblock_pod_enum_and_devirtualizes_capturing_closure() {
    let source = r#"
enum Res:
    Ok(v: Int)
    Err(e: Int)

def parse_even(x: Int) -> Res:
    if (x & 1) == 0:
        return Res.Ok(x * 2)
    return Res.Err(-1)

def apply(f: fn(Int) -> Int, v: Int) -> Int:
    return f(v)

def main() -> Int:
    offset := 5
    cls := fn(a: Int) -> Int: a + offset
    val := apply(cls, 10)
    match parse_even(val):
        Res.Ok(n):
            return n
        Res.Err(e):
            return e
"#;
    let (original, types) = executable(source);
    let entry = entry_function(&original);
    let before = run_legacy(&original, &types, entry);
    assert_eq!(before.value, ExecutionValue::Int(-1));

    let mut optimized = original.clone();
    run_optimization_with_lto(&mut optimized, &types, OptimizationLevel::O2, true).unwrap();
    assert_eq!(direct_call_count(&optimized), 0);
    assert!(verify_mir(&optimized, &types).is_empty());
    let after = run_legacy(&optimized, &types, entry);
    assert_eq!(after.value, before.value);
}

#[test]
fn inlined_closure_allocation_requires_a_remaining_use() {
    for (tail, expected) in [
        ("return y", 42),
        ("fs := [f]\n    g := fs[0]\n    return g(y)", 44),
    ] {
        let source = format!(
            "def main() -> Int:\n    offset := 2\n    f := fn(x: Int) -> Int: x + offset\n    y := f(40)\n    {tail}\n"
        );
        let (mut program, types) = executable(&source);
        let entry = entry_function(&program);
        run_optimization_with_lto(&mut program, &types, OptimizationLevel::O3, true).unwrap();
        assert!(verify_mir(&program, &types).is_empty());
        let allocated = program
            .function_blocks(program.function(entry).unwrap())
            .iter()
            .flat_map(|&block| program.block_instructions(program.block(block).unwrap()))
            .any(|&id| {
                matches!(
                    program.instruction(id).unwrap().kind,
                    InstructionKind::Assign {
                        value: Rvalue::MakeClosure { .. },
                        ..
                    }
                )
            });
        assert_eq!(allocated, expected == 44);
        assert_eq!(
            run_legacy(&program, &types, entry).value,
            ExecutionValue::Int(expected)
        );
    }
}

#[test]
fn fuse_only_unobservable_immediately_awaited_integer_tasks() {
    for (declarations, body, caller, expected_calls) in [
        ("", "return x * 3 + 1", "print(calc(5).await)", 0),
        (
            "",
            "return x * 3 + 1",
            "t := calc(5)\n    print(t.await)\n    print(t.await)",
            1,
        ),
        ("", "print(x)\n    return x", "print(calc(5).await)", 1),
        ("", "return 8 / x", "print(calc(5).await)", 1),
        (
            "extern \"C\":\n    def lpp_async_tasks_completed() -> Int\n",
            "return x + 1",
            "print(calc(5).await)\n    print(lpp_async_tasks_completed())",
            1,
        ),
    ] {
        let source = format!(
            "{declarations}\nasync def calc(x: Int) -> Int:\n    {body}\n\nasync def main():\n    {caller}\n"
        );
        let (mut program, types) = executable(&source);
        assert_eq!(direct_call_count(&program), 1);
        run_optimization_with_lto(&mut program, &types, OptimizationLevel::O3, true).unwrap();
        assert!(verify_mir(&program, &types).is_empty());
        assert_eq!(direct_call_count(&program), expected_calls, "{source}");
    }
}

#[test]
fn inlining_struct_parameter_field_mutation_preserves_valid_mir() {
    let source = concat!(
        "struct Counter:\n",
        "    value: Int\n",
        "\n",
        "def bump(c: Counter, delta: Int) -> Void:\n",
        "    c.value = c.value + delta\n",
        "\n",
        "def main() -> Int:\n",
        "    c := Counter(10)\n",
        "    bump(c, 5)\n",
        "    bump(c, 7)\n",
        "    return c.value\n",
    );
    let (mut program, types) = executable(source);
    let entry = entry_function(&program);
    let before = run_legacy(&program, &types, entry);
    assert_eq!(before.value, ExecutionValue::Int(22));

    run_optimization_with_lto(&mut program, &types, OptimizationLevel::O2, true).unwrap();
    assert!(verify_mir(&program, &types).is_empty());
    assert_eq!(direct_call_count(&program), 0);
    let after = run_legacy(&program, &types, entry);
    assert_eq!(after.value, ExecutionValue::Int(22));
}
