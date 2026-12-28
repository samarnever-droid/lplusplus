use std::collections::{HashSet, VecDeque};

use super::*;

pub(super) struct FunctionLowerSpec<'a> {
    pub(super) mir_id: MirFunctionId,
    pub(super) function: &'a MirFunction,
    pub(super) export_name: &'a str,
    pub(super) source_name: &'a str,
    pub(super) debug_info: bool,
}

/// Recognize a terminal self-call followed only by wrapping Int addition.
/// The independent addend has already been evaluated. Reassociation is exact
/// modulo 2^64, and the earlier calls keep their original evaluation order.
fn additive_tail<'a>(
    program: &'a MirProgram,
    id: MirFunctionId,
    block: &lpp_mir::BasicBlock,
) -> Option<(Operand, &'a [Operand])> {
    let Terminator::Return(Some(Operand::Copy(result))) = block.terminator else {
        return None;
    };
    let [.., call, add] = program.block_instructions(block) else {
        return None;
    };
    let InstructionKind::Assign {
        target: sum,
        value:
            Rvalue::Binary {
                operator: BinaryOperator::Add,
                left,
                right,
            },
    } = program.instruction(*add)?.kind
    else {
        return None;
    };
    let InstructionKind::Assign {
        target,
        value:
            Rvalue::Call {
                callee: Operand::Function(callee),
                arguments,
            },
    } = program.instruction(*call)?.kind
    else {
        return None;
    };
    if sum != result || id != callee || left == right {
        return None;
    }
    let addend = if left == Operand::Copy(target) {
        right
    } else if right == Operand::Copy(target) {
        left
    } else {
        return None;
    };
    Some((addend, program.operands(arguments)))
}

// No address exposure, managed cleanup, suspension, or foreign calls can
// cross the back edge. Restrict the recurrence to ordinary Int parameters.
fn can_accumulate(
    program: &MirProgram,
    types: &TypeInterner,
    id: MirFunctionId,
    function: &MirFunction,
) -> bool {
    let int = TypeKind::Primitive(PrimitiveType::Int);
    if function.kind != MirFunctionKind::Function
        || types.kind(function.return_type) != int
        || program.function_attrs(id) != Default::default()
        || !program
            .function_parameters(function)
            .iter()
            .all(|&p| types.kind(program.local(p).unwrap().ty) == int)
    {
        return false;
    }
    let is_int = |op: &Operand| match op {
        Operand::Constant(Constant::Integer(_)) => true,
        Operand::Copy(local) => types.kind(program.local(*local).unwrap().ty) == int,
        _ => false,
    };
    let mut found = false;
    for &bid in program.function_blocks(function) {
        let block = program.block(bid).unwrap();
        if let Terminator::Return(Some(value)) = block.terminator
            && !is_int(&value)
        {
            return false;
        }
        if let Some((addend, args)) = additive_tail(program, id, block) {
            if !is_int(&addend)
                || !args.iter().all(is_int)
                || args.len() != program.function_parameters(function).len()
            {
                return false;
            }
            found = true;
        }
        for &iid in program.block_instructions(block) {
            let InstructionKind::Assign { value, .. } = program.instruction(iid).unwrap().kind
            else {
                return false;
            };
            match value {
                Rvalue::Binary { .. } | Rvalue::Unary { .. } | Rvalue::Use(_) => {}
                Rvalue::Call {
                    callee: Operand::Function(target),
                    ..
                } if target == id => {}
                _ => return false,
            }
        }
    }
    found
        && program.function_locals(function).iter().all(|&local| {
            matches!(
                types.kind(program.local(local).unwrap().ty),
                TypeKind::Primitive(PrimitiveType::Int | PrimitiveType::Bool)
            )
        })
}

// When a freshly constructed Frame enum flows through a small copy-only
// join into a match, the incoming edge already determines the arm. Replay
// the copies (the payload may remain live) and skip the second branch.
fn known_match_arm<'a>(
    inst: &'a Inst,
    block: &lpp_mir::BasicBlock,
) -> Option<(&'a [lpp_mir::InstructionId], BasicBlockId)> {
    let p = inst.program;
    let Terminator::Goto(next) = block.terminator else {
        return None;
    };
    let join = p.block(next)?;
    let Terminator::SwitchEnum {
        subject: Operand::Copy(mut local),
        targets,
        ..
    } = join.terminator
    else {
        return None;
    };
    let copies = p.block_instructions(join);
    if copies.len() > 4 || !inst.frame_words.contains_key(&local) {
        return None;
    }
    for &id in copies.iter().rev() {
        let InstructionKind::Assign {
            target,
            value: Rvalue::Use(Operand::Copy(src)),
        } = p.instruction(id)?.kind
        else {
            return None;
        };
        if !inst.frame_words.contains_key(&target) {
            return None;
        }
        if target == local {
            local = src;
        }
    }
    for &id in p.block_instructions(block).iter().rev() {
        match p.instruction(id)?.kind {
            InstructionKind::Assign {
                target,
                value: Rvalue::Use(Operand::Copy(src)),
            } if target == local => local = src,
            InstructionKind::Assign {
                target,
                value: Rvalue::ConstructVariant { variant, .. },
            } if target == local => {
                let tag = p.variant(variant)?.ordinal as usize;
                return Some((copies, *p.switch_targets(targets).get(tag)?));
            }
            _ => return None,
        }
    }
    None
}

// A terminal comparison that immediately returns its argument can also
// be tested at a recursive call site. Restrict this to the same pure
// integer functions accepted by the accumulator transform.
fn recursive_identity_guard(inst: &Inst) -> Option<(IntCC, i64)> {
    let p = inst.program;
    let &[param] = p.function_parameters(inst.function) else {
        return None;
    };
    let entry = p.block(inst.function.entry)?;
    let Terminator::Branch {
        condition: Operand::Copy(cond),
        then_block,
        ..
    } = entry.terminator
    else {
        return None;
    };
    let &[test] = p.block_instructions(entry) else {
        return None;
    };
    let InstructionKind::Assign {
        target,
        value:
            Rvalue::Binary {
                left: Operand::Copy(arg),
                operator,
                right: Operand::Constant(Constant::Integer(limit)),
            },
    } = p.instruction(test)?.kind
    else {
        return None;
    };
    let ret = p.block(then_block)?;
    if arg != param
        || target != cond
        || !p.block_instructions(ret).is_empty()
        || ret.terminator != Terminator::Return(Some(Operand::Copy(param)))
    {
        return None;
    }
    let cc = match operator {
        BinaryOperator::Less => IntCC::SignedLessThan,
        BinaryOperator::LessEqual => IntCC::SignedLessThanOrEqual,
        BinaryOperator::Greater => IntCC::SignedGreaterThan,
        BinaryOperator::GreaterEqual => IntCC::SignedGreaterThanOrEqual,
        _ => return None,
    };
    Some((cc, limit))
}

// A single-block integer loop ending in i = i + 1, with an otherwise
// untouched counter and a single comparison i < bound on the back edge.
// Keep a scalar path for short trips and non-multiples of four.
fn unroll_guard(
    inst: &Inst,
    body: BasicBlockId,
) -> Option<(MirLocalId, i64, lpp_mir::InstructionId)> {
    let p = inst.program;
    let block = p.block(body)?;
    let Terminator::Goto(header) = block.terminator else {
        return None;
    };
    let header = p.block(header)?;
    let Terminator::Branch {
        condition: Operand::Copy(cond),
        then_block,
        ..
    } = header.terminator
    else {
        return None;
    };
    let &[test] = p.block_instructions(header) else {
        return None;
    };
    let InstructionKind::Assign {
        target,
        value:
            Rvalue::Binary {
                left: Operand::Copy(counter),
                operator: BinaryOperator::Less,
                right: Operand::Constant(Constant::Integer(bound)),
            },
    } = p.instruction(test)?.kind
    else {
        return None;
    };
    let integer =
        |l| inst.types.kind(p.local(l).unwrap().ty) == TypeKind::Primitive(PrimitiveType::Int);
    if then_block != body
        || cond != target
        || !integer(counter)
        || inst.capture_slots.contains_key(&counter)
    {
        return None;
    }
    let [prefix @ .., add, store] = p.block_instructions(block) else {
        return None;
    };
    let InstructionKind::Assign {
        target: tmp,
        value:
            Rvalue::Binary {
                left: Operand::Copy(src),
                operator: BinaryOperator::Add,
                right: Operand::Constant(Constant::Integer(1)),
            },
    } = p.instruction(*add)?.kind
    else {
        return None;
    };
    let InstructionKind::Store {
        place,
        value: Operand::Copy(result),
    } = p.instruction(*store)?.kind
    else {
        return None;
    };
    let dest = p.place(place)?;
    if src != counter
        || tmp != result
        || dest.root != counter
        || !p.place_projections(dest).is_empty()
        || prefix.len() > 14
    {
        return None;
    }
    let mut reads_frame = false;
    for &id in prefix {
        match p.instruction(id)?.kind {
            InstructionKind::Assign { target, value } if target != counter && integer(target) => {
                match value {
                    Rvalue::Use(_) | Rvalue::Binary { .. } | Rvalue::Unary { .. } => {}
                    Rvalue::Load(place) if inst.frame_words.contains_key(&p.place(place)?.root) => {
                        reads_frame = true;
                    }
                    _ => return None,
                }
            }
            InstructionKind::Store { place, .. } => {
                let place = p.place(place)?;
                if place.root == counter
                    || !integer(place.root)
                    || !p.place_projections(place).is_empty()
                    || inst.capture_slots.contains_key(&place.root)
                {
                    return None;
                }
            }
            _ => return None,
        }
    }
    reads_frame.then_some((counter, bound.checked_sub(3)?, test))
}

impl<'m> Lowering<'m> {
    // Split small integer-only Frame aggregates into SSA variables. Require
    // every use to be a field access, tag switch or copy between such frames.
    // Reject a whole type on any exception so a copy chain can never cross
    // between the scalar and address representations.
    fn scalar_frames(
        &self,
        program: &MirProgram,
        types: &TypeInterner,
        id: MirFunctionId,
        function: &MirFunction,
    ) -> BTreeMap<MirLocalId, usize> {
        let mut candidates = BTreeMap::new();
        let local_ty = |l| program.local(l).unwrap().ty;
        for &local in program.function_locals(function) {
            let Some(&size) = self.stack_locals.get(&(id, local)) else {
                continue;
            };
            if size == 0
                || size > 32
                || !size.is_multiple_of(8)
                || program.function_parameters(function).contains(&local)
            {
                continue;
            }
            let Some(agg) = self.aggregates.aggregate_for(local_ty(local)) else {
                continue;
            };
            let layout = &self.layouts[&agg];
            if layout.total_size == size
                && layout
                    .struct_fields
                    .iter()
                    .chain(layout.variant_fields.iter().flatten())
                    .all(|slot| {
                        matches!(types.kind(slot.ty), TypeKind::Primitive(PrimitiveType::Int))
                            && slot.offset.is_multiple_of(8)
                    })
            {
                candidates.insert(local, size as usize / 8);
            }
        }
        if candidates.is_empty() {
            return candidates;
        }
        let mut rejected = BTreeSet::new();
        let mut reject = |op| {
            if let Operand::Copy(local) = op
                && candidates.contains_key(&local)
            {
                rejected.insert(local_ty(local));
            }
        };
        for &bid in program.function_blocks(function) {
            let block = program.block(bid).unwrap();
            for &iid in program.block_instructions(block) {
                let kind = program.instruction(iid).unwrap().kind;
                if let InstructionKind::Store { place, value } = kind {
                    let place = program.place(place).unwrap();
                    if candidates.contains_key(&place.root)
                        && matches!(
                            program.place_projections(place),
                            [PlaceProjection::Field(_)]
                        )
                    {
                        // Only a direct write to an integer field. Whole-place,
                        // indexed and indirect stores still reject the frame.
                        reject(value);
                        continue;
                    }
                }
                if let InstructionKind::Assign { target, value } = kind {
                    match value {
                        Rvalue::Use(Operand::Copy(src))
                            if candidates.contains_key(&src)
                                && candidates.contains_key(&target)
                                && local_ty(src) == local_ty(target) =>
                        {
                            continue;
                        }
                        Rvalue::ConstructStruct { .. } | Rvalue::ConstructVariant { .. } => {}
                        Rvalue::Load(place)
                            if !candidates.contains_key(&target)
                                && matches!(
                                    program.place_projections(program.place(place).unwrap()),
                                    [PlaceProjection::Field(_)]
                                        | [PlaceProjection::Downcast(_), PlaceProjection::Field(_)]
                                ) =>
                        {
                            continue;
                        }
                        _ => reject(Operand::Copy(target)),
                    }
                }
                lpp_mir::instruction_operands(program, kind)
                    .into_iter()
                    .for_each(&mut reject);
            }
            if !matches!(block.terminator, Terminator::SwitchEnum { .. }) {
                lpp_mir::terminator_operands(block.terminator)
                    .into_iter()
                    .for_each(&mut reject);
            }
        }
        candidates.retain(|&local, _| !rejected.contains(&local_ty(local)));
        candidates
    }

    pub(super) fn lower_function(
        &mut self,
        program: &MirProgram,
        types: &TypeInterner,
        spec: FunctionLowerSpec<'_>,
    ) -> Result<(), CodegenError> {
        let FunctionLowerSpec {
            mir_id,
            function,
            export_name,
            source_name,
            debug_info,
        } = spec;
        let func_id = *self
            .func_ids
            .get(&mir_id)
            .expect("declare ran before lowering");

        let is_closure = matches!(function.kind, MirFunctionKind::Closure);
        let capture_locals: Vec<MirLocalId> = program
            .function_parameters(function)
            .iter()
            .copied()
            .filter(|local| {
                matches!(
                    program
                        .local(*local)
                        .expect("validated MIR retains locals")
                        .kind,
                    lpp_mir::MirLocalKind::Capture
                )
            })
            .collect();
        let mut capture_slots: HashMap<MirLocalId, u32> = HashMap::new();
        for (i, &local) in capture_locals.iter().enumerate() {
            capture_slots.insert(local, i as u32);
        }

        let mut sig = self.module.make_signature();
        if is_closure {
            sig.params.push(AbiParam::new(cltypes::I64));
        }
        for &param in program.function_parameters(function) {
            if is_closure && capture_locals.contains(&param) {
                continue;
            }
            let ty = program
                .local(param)
                .expect("validated MIR retains locals")
                .ty;
            sig.params
                .push(AbiParam::new(check_value_type(types, ty, mir_id)?));
        }
        if let Some(cl) = machine_type(types, function.return_type) {
            sig.returns.push(AbiParam::new(cl));
        }

        let (reachable, used_locals) =
            collect_reachable_and_used_cranelift(program, function, &capture_locals);

        let mut ctx = self.module.make_context();
        ctx.func.signature = sig;
        ctx.func.name = UserFuncName::user(0, mir_id.raw());
        let mut fn_ctx = FunctionBuilderContext::new();
        {
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);

            // Every reachable MIR local gets a cranelift variable (with dense
            // indexing so dead dispatch-tree temps emit zero stack slots).
            let locals = program.function_locals(function);
            let mut local_vars: HashMap<MirLocalId, Variable> = HashMap::new();
            let mut next_var = 0usize;
            for &local in locals {
                if !used_locals.contains(&local) {
                    continue;
                }
                let ty = program
                    .local(local)
                    .expect("validated MIR retains locals")
                    .ty;
                let cl = machine_type(types, ty).unwrap_or(cltypes::I8);
                let variable = Variable::new(next_var);
                next_var += 1;
                builder.declare_var(variable, cl);
                local_vars.insert(local, variable);
            }

            let mut cl_blocks: HashMap<BasicBlockId, Block> = HashMap::new();
            for &block in program.function_blocks(function) {
                if reachable.contains(&block) {
                    cl_blocks.insert(block, builder.create_block());
                }
            }

            let entry = *cl_blocks
                .get(&function.entry)
                .expect("every function has its entry block");
            builder.switch_to_block(entry);
            builder.append_block_params_for_function_params(entry);
            let param_vals: Vec<Value> = builder.block_params(entry).to_vec();
            let params = program.function_parameters(function);
            let env_var = if is_closure {
                let env_val = param_vals[0];
                let variable = Variable::new(next_var);
                builder.declare_var(variable, cltypes::I64);
                next_var += 1;
                builder.def_var(variable, env_val);
                for (i, &local) in capture_locals.iter().enumerate() {
                    let view =
                        builder
                            .ins()
                            .load(cltypes::I64, MemFlags::new(), env_val, (8 * i) as i32);
                    let variable = *local_vars
                        .get(&local)
                        .expect("capture parameters are locals");
                    builder.def_var(variable, view);
                }
                Some(variable)
            } else {
                None
            };
            let mut user_index = 0usize;
            for &param in params {
                if is_closure && capture_locals.contains(&param) {
                    continue;
                }
                let variable = *local_vars.get(&param).expect("parameters are locals");
                builder.def_var(
                    variable,
                    param_vals[if is_closure { 1 } else { 0 } + user_index],
                );
                user_index += 1;
            }

            let mut frame_words = HashMap::new();
            if !debug_info
                && self.module.isa().flags().opt_level()
                    == cranelift_codegen::settings::OptLevel::Speed
            {
                for (local, count) in self.scalar_frames(program, types, mir_id, function) {
                    if !used_locals.contains(&local) {
                        continue;
                    }
                    let mut words = Vec::with_capacity(count);
                    for _ in 0..count {
                        let word = Variable::new(next_var);
                        next_var += 1;
                        builder.declare_var(word, cltypes::I64);
                        words.push(word);
                    }
                    frame_words.insert(local, words);
                }
            }

            // Zero-init only reachable non-parameter value locals; the 4B
            // invariant keeps the reads sound. Non-escaping `Frame` POD
            // structs/tuples sit directly in a sized `StackSlot` (0 B heap,
            // 0 atomics); heap-managed locals zero to null.
            for &local in locals {
                if !used_locals.contains(&local) {
                    continue;
                }
                if !params.contains(&local) && !frame_words.contains_key(&local) {
                    let variable = *local_vars.get(&local).expect("local variable");
                    if let Some(&stack_bytes) = self.stack_locals.get(&(mir_id, local)) {
                        let slot = builder.func.create_sized_stack_slot(StackSlotData {
                            kind: StackSlotKind::ExplicitSlot,
                            size: stack_bytes,
                            align_shift: 3,
                        });
                        let addr = builder.ins().stack_addr(cltypes::I64, slot, 0);
                        builder.def_var(variable, addr);
                        continue;
                    }
                    let ty = program
                        .local(local)
                        .expect("validated MIR retains locals")
                        .ty;
                    if let Some(cl) = machine_type(types, ty) {
                        let zero = match cl {
                            cltypes::I8 => builder.ins().iconst(cltypes::I8, 0),
                            cltypes::I16 => builder.ins().iconst(cltypes::I16, 0),
                            cltypes::I32 => builder.ins().iconst(cltypes::I32, 0),
                            cltypes::I64 => builder.ins().iconst(cltypes::I64, 0),
                            cltypes::F64 => builder.ins().f64const(0.0),
                            cltypes::F32 => builder.ins().f32const(0.0),
                            cltypes::I64X2 => {
                                let zero_lane = builder.ins().iconst(cltypes::I64, 0);
                                builder.ins().splat(cltypes::I64X2, zero_lane)
                            }
                            _ => unreachable!("slice machine types"),
                        };
                        builder.def_var(variable, zero);
                    }
                }
            }

            if self.pgo_fingerprint.is_some() {
                let pgo_ref = self.import_ref(&mut builder, IMP_PGO_HIT);
                let function_id = builder.ins().iconst(cltypes::I64, i64::from(mir_id.raw()));
                builder.ins().call(pgo_ref, &[function_id]);
            }

            // The entry block is lowered first (it already holds the
            // parameter defs and zero inits); cranelift forbids
            // switching back to a block that is not pristine. Every
            // other block is lowered in `MirFunctionId`-block order.
            let blocks = program.function_blocks(function);
            let inst = Inst {
                program,
                types,
                local_vars: &local_vars,
                frame_words: &frame_words,
                env_var,
                capture_slots: &capture_slots,
                mir_id,
                function,
            };
            // A separate loop header keeps ABI parameter binding and
            // accumulator initialization outside the recursive back edge.
            let accumulator = if !debug_info
                && self.pgo_fingerprint.is_none()
                && self.module.isa().flags().opt_level()
                    == cranelift_codegen::settings::OptLevel::Speed
                && can_accumulate(program, types, mir_id, function)
            {
                let var = Variable::new(next_var);
                builder.declare_var(var, cltypes::I64);
                let zero = builder.ins().iconst(cltypes::I64, 0);
                builder.def_var(var, zero);
                let header = builder.create_block();
                builder.ins().jump(header, &[]);
                builder.switch_to_block(header);
                cl_blocks.insert(function.entry, header);
                Some(var)
            } else {
                None
            };
            self.lower_block(
                &inst,
                &mut builder,
                &cl_blocks,
                function.entry,
                false,
                accumulator,
            )?;
            for &block in blocks {
                if block == function.entry || !reachable.contains(&block) {
                    continue;
                }
                self.lower_block(&inst, &mut builder, &cl_blocks, block, true, accumulator)?;
            }

            builder.seal_all_blocks();
            builder.finalize();
        }

        self.module
            .define_function(func_id, &mut ctx)
            .map_err(|e| verify_failed(Some(mir_id), format!("define function: {e:?}")))?;

        if debug_info && let Some(compiled) = ctx.compiled_code() {
            let srclocs = compiled
                .buffer
                .get_srclocs_sorted()
                .iter()
                .map(|m| (m.start, m.loc))
                .collect();
            self.debug_records
                .push(crate::dwarf::CompiledDebugFunction {
                    export_name: export_name.to_string(),
                    source_name: source_name.to_string(),
                    origin_raw: function.origin.raw(),
                    code_len: compiled.buffer.data().len() as u32,
                    srclocs,
                });
        }

        Ok(())
    }

    pub(super) fn lower_block(
        &mut self,
        inst: &Inst,
        builder: &mut FunctionBuilder,
        cl_blocks: &HashMap<BasicBlockId, Block>,
        block: BasicBlockId,
        switch: bool,
        accumulator: Option<Variable>,
    ) -> Result<(), CodegenError> {
        let cl_block = *cl_blocks.get(&block).expect("block mapping");
        let basic = inst
            .program
            .block(block)
            .expect("validated MIR retains blocks");
        if switch {
            builder.switch_to_block(cl_block);
        }
        let tail = accumulator.and_then(|_| additive_tail(inst.program, inst.mir_id, basic));
        let instructions = inst.program.block_instructions(basic);
        if self.pgo_fingerprint.is_none()
            && !inst.frame_words.is_empty()
            && let Some((counter, limit, test)) = unroll_guard(inst, block)
        {
            // i < bound - 3 guarantees three further taken back edges
            // without signed overflow. Replay the test for its local write.
            let i = builder.use_var(inst.local_vars[&counter]);
            let enough = builder.ins().icmp_imm(IntCC::SignedLessThan, i, limit);
            let bulk = builder.create_block();
            let last = builder.create_block();
            builder.ins().brif(enough, bulk, &[], last, &[]);
            builder.switch_to_block(bulk);
            for _ in 0..3 {
                for &id in instructions {
                    self.lower_instr(inst, builder, inst.program.instruction(id).unwrap())?;
                }
                self.lower_instr(inst, builder, inst.program.instruction(test).unwrap())?;
            }
            builder.ins().jump(last, &[]);
            builder.switch_to_block(last);
        }
        let count = if tail.is_some() {
            instructions.len() - 2
        } else {
            instructions.len()
        };
        for &instruction in &instructions[..count] {
            let instr = inst
                .program
                .instruction(instruction)
                .expect("validated MIR retains instructions");
            builder.set_srcloc(cranelift_codegen::ir::SourceLoc::new(instr.origin.raw()));
            if accumulator.is_some()
                && let InstructionKind::Assign {
                    target,
                    value:
                        Rvalue::Call {
                            callee: Operand::Function(id),
                            arguments,
                        },
                } = instr.kind
                && id == inst.mir_id
                && let Some((cc, limit)) = recursive_identity_guard(inst)
                && let &[arg] = inst.program.operands(arguments)
            {
                let arg = self.operand_value(inst, builder, &arg)?;
                let done = builder.create_block();
                let call = builder.create_block();
                let base = builder.ins().icmp_imm(cc, arg, limit);
                builder.def_var(inst.local_vars[&target], arg);
                builder.ins().brif(base, done, &[], call, &[]);
                builder.switch_to_block(call);
                let callee = self
                    .module
                    .declare_func_in_func(self.func_ids[&id], builder.func);
                let result = builder.ins().call(callee, &[arg]);
                let value = builder.func.dfg.first_result(result);
                builder.def_var(inst.local_vars[&target], value);
                builder.ins().jump(done, &[]);
                builder.switch_to_block(done);
            } else {
                self.lower_instr(inst, builder, instr)?;
            }
        }
        if !inst.frame_words.is_empty()
            && let Some((copies, arm)) = known_match_arm(inst, basic)
        {
            for &id in copies {
                self.lower_instr(inst, builder, inst.program.instruction(id).unwrap())?;
            }
            builder.ins().jump(cl_blocks[&arm], &[]);
            return Ok(());
        }
        builder.set_srcloc(cranelift_codegen::ir::SourceLoc::new(basic.origin.raw()));
        if let Some(acc) = accumulator
            && let Terminator::Return(Some(result)) = basic.terminator
        {
            let partial = builder.use_var(acc);
            let term = tail.map_or(result, |(addend, _)| addend);
            let value = self.operand_value(inst, builder, &term)?;
            let sum = builder.ins().iadd(partial, value);
            if let Some((_, args)) = tail {
                // Read all arguments before rebinding any parameter.
                let values = args
                    .iter()
                    .map(|op| self.operand_value(inst, builder, op))
                    .collect::<Result<Vec<_>, _>>()?;
                for (param, value) in inst
                    .program
                    .function_parameters(inst.function)
                    .iter()
                    .zip(values)
                {
                    builder.def_var(inst.local_vars[param], value);
                }
                builder.def_var(acc, sum);
                builder.ins().jump(cl_blocks[&inst.function.entry], &[]);
            } else {
                builder.ins().return_(&[sum]);
            }
            return Ok(());
        }
        self.lower_terminator(inst, builder, &basic.terminator, cl_blocks)
    }

    pub(super) fn lower_instr(
        &mut self,
        inst: &Inst,
        builder: &mut FunctionBuilder,
        instruction: &lpp_mir::Instruction,
    ) -> Result<(), CodegenError> {
        match &instruction.kind {
            InstructionKind::Store { place, value } => {
                self.lower_store(inst, builder, *place, value)
            }
            InstructionKind::Assign { target, value } => {
                self.lower_assign(inst, builder, *target, value)
            }
        }
    }

    /// A value operand that becomes an owner: a `Copy` of a managed
    /// local retains for the new owner (the source keeps its own
    /// reference and releases it on overwrite or exit).
    pub(super) fn owned_value(
        &mut self,
        inst: &Inst,
        builder: &mut FunctionBuilder,
        operand: &Operand,
    ) -> Result<Value, CodegenError> {
        let value = self.operand_value(inst, builder, operand)?;
        if let Operand::Copy(local) = operand {
            let ty = inst
                .program
                .local(*local)
                .expect("validated MIR retains every local")
                .ty;
            if is_managed(inst.types, ty) {
                self.arc_retain(builder, value);
            }
        }
        Ok(value)
    }

    /// Walk the projection chain up to (but excluding) the final step.
    /// Intermediate steps always yield a base pointer: a struct field
    /// load or an ARC-list element read.
    pub(super) fn place_chain_base(
        &mut self,
        inst: &Inst,
        builder: &mut FunctionBuilder,
        resolution: &PlaceResolution,
    ) -> Result<Value, CodegenError> {
        let mut base = {
            let variable = *inst
                .local_vars
                .get(&resolution.root)
                .expect("validated MIR retains local variables");
            builder.use_var(variable)
        };
        for step in resolution.steps.iter().take(resolution.steps.len() - 1) {
            base = match step {
                PlaceStep::Field { offset, .. } => {
                    builder
                        .ins()
                        .load(cltypes::I64, MemFlags::new(), base, *offset as i32)
                }
                PlaceStep::ListIndex { index, .. } => {
                    let idx = self.operand_value(inst, builder, index)?;
                    let func_ref = self.import_ref(builder, IMP_LIST_GET_ARC);
                    let call = builder.ins().call(func_ref, &[base, idx]);
                    builder.func.dfg.first_result(call)
                }
            };
        }
        Ok(base)
    }

    pub(super) fn lower_store(
        &mut self,
        inst: &Inst,
        builder: &mut FunctionBuilder,
        place: lpp_mir::MirPlaceId,
        value: &Operand,
    ) -> Result<(), CodegenError> {
        let resolution = resolve_place(
            inst.program,
            inst.types,
            place,
            &self.aggregates,
            &self.layouts,
            inst.mir_id,
            true,
        )?;

        if let Some(words) = inst.frame_words.get(&resolution.root)
            && let [PlaceStep::Field { offset, .. }] = resolution.steps.as_slice()
        {
            let value = self.operand_value(inst, builder, value)?;
            let stored = coerce_to(builder, value, cltypes::I64);
            builder.def_var(words[*offset as usize / 8], stored);
            return Ok(());
        }

        if resolution.steps.is_empty() {
            // Bare local: cell death, then the new value lands. A
            // `Copy` source retains for the new owner first (the
            // interpreter's order: the rvalue completes before the
            // old value dies).
            //
            // A capture local is a *view* of the env slot: the slot
            // owns the reference, the local holds none. The writeback
            // below performs the single old-value release; releasing
            // the local's value here as well would double-free the
            // captured object (the env slot and the view alias one
            // reference).
            let is_capture = inst.capture_slots.contains_key(&resolution.root);
            let new_value = self.owned_value(inst, builder, value)?;
            let variable = *inst
                .local_vars
                .get(&resolution.root)
                .expect("validated MIR retains local variables");
            if is_managed(inst.types, resolution.ty) && !is_capture {
                let old = builder.use_var(variable);
                self.arc_release(builder, old);
            }
            builder.def_var(variable, new_value);
            // A capture store is the env-slot writeback: the env slot
            // is the reference owner, the local is a view refreshed to
            // the stored value (retain-then-release order, as above).
            if let Some(&slot) = inst.capture_slots.get(&resolution.root) {
                let env = builder.use_var(inst.env_var.expect("closure env"));
                if is_managed(inst.types, resolution.ty)
                    && self.shared_types.contains(&inst.function.ty)
                {
                    let offset = builder.ins().iconst(cltypes::I64, 8 * i64::from(slot));
                    let replace = self.import_ref(builder, IMP_ARC_REPLACE_OWNED);
                    builder.ins().call(replace, &[env, offset, new_value]);
                    return Ok(());
                }
                if is_managed(inst.types, resolution.ty) {
                    let old =
                        builder
                            .ins()
                            .load(cltypes::I64, MemFlags::new(), env, 8 * slot as i32);
                    self.arc_release(builder, old);
                }
                builder
                    .ins()
                    .store(MemFlags::new(), new_value, env, 8 * slot as i32);
            }
            return Ok(());
        }

        match resolution.steps.last().expect("non-empty projections") {
            PlaceStep::Field {
                offset,
                ty,
                owner_ty,
                managed,
            } => {
                let base = self.place_chain_base(inst, builder, &resolution)?;
                let new_value = self.owned_value(inst, builder, value)?;
                if *managed && self.shared_types.contains(owner_ty) {
                    let offset = builder.ins().iconst(cltypes::I64, i64::from(*offset));
                    let replace = self.import_ref(builder, IMP_ARC_REPLACE_OWNED);
                    builder.ins().call(replace, &[base, offset, new_value]);
                    return Ok(());
                }
                if *managed {
                    let old =
                        builder
                            .ins()
                            .load(cltypes::I64, MemFlags::new(), base, *offset as i32);
                    self.arc_release(builder, old);
                }
                let field_type = machine_type(inst.types, *ty).expect("checked by the pre-scan");
                let stored = coerce_to(builder, new_value, field_type);
                builder
                    .ins()
                    .store(MemFlags::new(), stored, base, *offset as i32);
                Ok(())
            }
            PlaceStep::ListIndex { element, .. } => {
                let base = self.place_chain_base(inst, builder, &resolution)?;
                let idx = {
                    let index = resolution.steps.last().expect("non-empty projections");
                    let PlaceStep::ListIndex { index, .. } = index else {
                        unreachable!("list index step")
                    };
                    self.operand_value(inst, builder, index)?
                };
                match element_class(inst.types, *element, inst.mir_id)? {
                    ElementClass::Managed => {
                        // lpp_list_set_arc retains the new element and
                        // releases the replaced one (the interpreter's
                        // store_place, runtime-internal).
                        let new_value = self.operand_value(inst, builder, value)?;
                        let func_ref = self.import_ref(builder, IMP_LIST_SET_ARC);
                        builder.ins().call(func_ref, &[base, idx, new_value]);
                    }
                    ElementClass::Scalar => {
                        let raw = self.operand_value(inst, builder, value)?;
                        let stored = coerce_to(builder, raw, cltypes::I64);
                        self.scalar_list_store(inst.types, *element, builder, base, idx, stored);
                    }
                    ElementClass::Float => {
                        let raw = self.operand_value(inst, builder, value)?;
                        let stored = coerce_to(builder, raw, cltypes::F64);
                        let func_ref = self.import_ref(builder, IMP_LIST_SET_FLOAT);
                        builder.ins().call(func_ref, &[base, idx, stored]);
                    }
                    ElementClass::Bool => {
                        let raw = self.operand_value(inst, builder, value)?;
                        let stored = coerce_to(builder, raw, cltypes::I8);
                        let func_ref = self.import_ref(builder, IMP_LIST_SET_BOOL);
                        builder.ins().call(func_ref, &[base, idx, stored]);
                    }
                }
                Ok(())
            }
        }
    }
}

/// Collect blocks reachable from `function.entry` and locals referenced inside them.
fn collect_reachable_and_used_cranelift(
    program: &MirProgram,
    function: &MirFunction,
    capture_locals: &[MirLocalId],
) -> (HashSet<BasicBlockId>, HashSet<MirLocalId>) {
    let mut reachable = HashSet::new();
    let mut queue = VecDeque::new();
    reachable.insert(function.entry);
    queue.push_back(function.entry);
    while let Some(bb) = queue.pop_front() {
        let Some(block) = program.block(bb) else {
            continue;
        };
        match block.terminator {
            Terminator::Goto(t) => {
                if reachable.insert(t) {
                    queue.push_back(t);
                }
            }
            Terminator::Branch {
                then_block,
                else_block,
                ..
            } => {
                if reachable.insert(then_block) {
                    queue.push_back(then_block);
                }
                if reachable.insert(else_block) {
                    queue.push_back(else_block);
                }
            }
            Terminator::SwitchEnum { targets, .. } => {
                for &t in program.switch_targets(targets) {
                    if reachable.insert(t) {
                        queue.push_back(t);
                    }
                }
            }
            Terminator::Return(_) | Terminator::Unreachable => {}
        }
    }

    let mut used = HashSet::new();
    for &p in program.function_parameters(function) {
        used.insert(p);
    }
    for &c in capture_locals {
        used.insert(c);
    }
    let visit_op = |used: &mut HashSet<MirLocalId>, op: Operand| {
        if let Operand::Copy(l) = op {
            used.insert(l);
        }
    };
    let visit_place = |used: &mut HashSet<MirLocalId>, place_id| {
        if let Some(p) = program.place(place_id) {
            used.insert(p.root);
            for &proj in program.place_projections(p) {
                if let PlaceProjection::ListIndex(op) = proj {
                    visit_op(used, op);
                }
            }
        }
    };
    for &bb in &reachable {
        let Some(block) = program.block(bb) else {
            continue;
        };
        for &inst_id in program.block_instructions(block) {
            let Some(inst) = program.instruction(inst_id) else {
                continue;
            };
            match inst.kind {
                InstructionKind::Assign { target, value } => {
                    used.insert(target);
                    match value {
                        Rvalue::Use(op)
                        | Rvalue::Await(op)
                        | Rvalue::Spawn(op)
                        | Rvalue::ListLen(op) => visit_op(&mut used, op),
                        Rvalue::Unary { operand, .. } | Rvalue::Cast { value: operand, .. } => {
                            visit_op(&mut used, operand)
                        }
                        Rvalue::Binary { left, right, .. } => {
                            visit_op(&mut used, left);
                            visit_op(&mut used, right);
                        }
                        Rvalue::Load(place) => visit_place(&mut used, place),
                        Rvalue::Tuple(ops)
                        | Rvalue::List(ops)
                        | Rvalue::ConstructStruct { fields: ops, .. }
                        | Rvalue::ConstructVariant { fields: ops, .. }
                        | Rvalue::ExternalCall { arguments: ops, .. }
                        | Rvalue::Builtin { arguments: ops, .. }
                        | Rvalue::Intrinsic { arguments: ops, .. }
                        | Rvalue::MakeClosure { captures: ops, .. } => {
                            for &op in program.operands(ops) {
                                visit_op(&mut used, op);
                            }
                        }
                        Rvalue::Call { callee, arguments } => {
                            visit_op(&mut used, callee);
                            for &op in program.operands(arguments) {
                                visit_op(&mut used, op);
                            }
                        }
                    }
                }
                InstructionKind::Store { place, value } => {
                    visit_place(&mut used, place);
                    visit_op(&mut used, value);
                }
            }
        }
        match block.terminator {
            Terminator::Branch { condition, .. } => visit_op(&mut used, condition),
            Terminator::SwitchEnum { subject, .. } => visit_op(&mut used, subject),
            Terminator::Return(Some(op)) => visit_op(&mut used, op),
            _ => {}
        }
    }
    (reachable, used)
}
