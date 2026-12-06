use super::*;

impl Interpreter<'_> {
    pub(in crate::interpret) fn execute_entry(
        &mut self,
        function_id: MirFunctionId,
        arguments: &[ExecutionValue],
    ) -> Result<ExecutionValue, InterpreterError> {
        let Some(function) = self.program.function(function_id).copied() else {
            return Err(self.error(
                None,
                None,
                None,
                InterpreterErrorKind::MissingFunction(function_id),
            ));
        };
        let parameters = self.program.function_parameters(&function);
        if arguments.len() != parameters.len() {
            return Err(self.error(
                Some(function_id),
                None,
                Some(function.origin),
                InterpreterErrorKind::ArityMismatch {
                    expected: parameters.len(),
                    actual: arguments.len(),
                },
            ));
        }
        for (parameter, value) in parameters.iter().zip(arguments) {
            let local = self.program.local(*parameter).unwrap();
            if !value_matches_type(value, local.ty, self.types, self.program) {
                return Err(self.error(
                    Some(function_id),
                    None,
                    Some(local.origin),
                    InterpreterErrorKind::ValueTypeMismatch {
                        expected: local.ty,
                        actual: value.kind(),
                    },
                ));
            }
        }
        let mut runtime_arguments = Vec::with_capacity(arguments.len());
        for (parameter, value) in parameters.iter().zip(arguments) {
            let local = self.program.local(*parameter).unwrap();
            runtime_arguments.push(self.import_value(
                function_id,
                function.origin,
                value,
                Some(local.ty),
            )?);
        }
        // An async entry is auto-drained: the top-level task runs to
        // completion and the resolved value is exposed, not the task handle.
        let result = if function.kind == crate::MirFunctionKind::Async {
            let arguments = if self.arc.is_some() {
                // The task node takes the entry's argument references.
                std::mem::take(&mut runtime_arguments)
            } else {
                runtime_arguments.clone()
            };
            let id = self.allocate_heap(
                function_id,
                None,
                function.origin,
                HeapNode::Task {
                    function: function_id,
                    arguments,
                    closure: None,
                    result: None,
                },
                None,
            )?;
            self.mark_task_node(id, function_id);
            self.run_task(id, function_id, function.entry, function.origin, 0)?;
            let value = match &self.heap[id.0 as usize] {
                HeapNode::Task {
                    result: Some(value),
                    ..
                } => value.clone(),
                _ => unreachable!("a drained task holds its result"),
            };
            // The entry result gains its own reference; the task node
            // keeps its share until the internal handle is dropped.
            if self.arc.is_some() {
                self.retain_owned(function_id, None, Some(function.origin), &value)?;
                self.drop_reference(
                    &RuntimeValue::Task(id),
                    Some(function_id),
                    None,
                    Some(function.origin),
                )?;
            }
            value
        } else {
            self.execute_function(function_id, &runtime_arguments, 0, None)?
        };
        let public = self.export_value(function_id, function.origin, &result)?;
        // The execution boundary holds no references: the entry result
        // is the last owned reference and is dropped before the balance
        // proof (the public outcome is a materialized copy).
        if self.arc.is_some() {
            self.drop_reference(&result, Some(function_id), None, Some(function.origin))?;
        }
        if !value_matches_type(&public, function.return_type, self.types, self.program) {
            return Err(self.error(
                Some(function_id),
                None,
                Some(function.origin),
                InterpreterErrorKind::ValueTypeMismatch {
                    expected: function.return_type,
                    actual: public.kind(),
                },
            ));
        }
        Ok(public)
    }

    /// Execute `function_id`. When the entry comes from a closure heap
    /// node (`capture_cell`), the closure's capture slots — which precede
    /// the closure parameters — are written back to that node on return so
    /// the captured cells persist across calls of the same closure value.
    pub(super) fn execute_function(
        &mut self,
        function_id: MirFunctionId,
        arguments: &[RuntimeValue],
        depth: usize,
        capture_cell: Option<HeapId>,
    ) -> Result<RuntimeValue, InterpreterError> {
        let Some(function) = self.program.function(function_id).copied() else {
            return Err(self.error(
                None,
                None,
                None,
                InterpreterErrorKind::MissingFunction(function_id),
            ));
        };
        if depth >= self.limits.max_call_depth {
            return Err(self.error(
                Some(function_id),
                None,
                Some(function.origin),
                InterpreterErrorKind::LimitExceeded(InterpreterLimit::CallDepth),
            ));
        }
        self.calls = self.calls.saturating_add(1);
        self.peak_call_depth = self.peak_call_depth.max(depth.saturating_add(1));
        let parameters = self.program.function_parameters(&function);
        if arguments.len() != parameters.len() {
            return Err(self.error(
                Some(function_id),
                None,
                Some(function.origin),
                InterpreterErrorKind::ArityMismatch {
                    expected: parameters.len(),
                    actual: arguments.len(),
                },
            ));
        }
        let mut frame = Frame::new(self.program.function_locals(&function));
        for (parameter, value) in parameters.iter().zip(arguments) {
            let local = self.program.local(*parameter).unwrap();
            self.reserve_runtime_clone(function_id, None, local.origin, value)?;
            frame.set(*parameter, value.clone());
        }

        let mut current = function.entry;
        loop {
            let block = self
                .program
                .block(current)
                .expect("verified MIR retains every block");
            for instruction_id in self.program.block_instructions(block) {
                let instruction = self.program.instruction(*instruction_id).unwrap();
                self.tick(function_id, current, instruction.origin)?;
                match instruction.kind {
                    InstructionKind::Assign { target, value } => {
                        let target_type = self.program.local(target).unwrap().ty;
                        let value = self.eval_rvalue(
                            (function_id, current, instruction.origin),
                            value,
                            &mut frame,
                            depth,
                            Some(target_type),
                        )?;
                        // Cell death on reassignment: the old value's
                        // reference is dropped before the new one lands.
                        if self.arc.is_some()
                            && let Some(old) = frame.get(target).cloned()
                        {
                            self.drop_reference(
                                &old,
                                Some(function_id),
                                Some(current),
                                Some(instruction.origin),
                            )?;
                        }
                        frame.set(target, value);
                    }
                    InstructionKind::Store { place, value } => {
                        let from_local = matches!(value, Operand::Copy(_));
                        let value = self.eval_operand(
                            function_id,
                            current,
                            instruction.origin,
                            value,
                            &frame,
                        )?;
                        // A place store from a local read creates a new
                        // owner: the read retains for the place and the
                        // source keeps its own reference.
                        if self.arc.is_some() && from_local && owns_heap_refs(&value) {
                            self.retain_owned(
                                function_id,
                                Some(current),
                                Some(instruction.origin),
                                &value,
                            )?;
                        }
                        self.store_place(
                            function_id,
                            current,
                            instruction.origin,
                            place,
                            value,
                            &mut frame,
                        )?;
                    }
                }
            }
            self.tick(function_id, current, block.origin)?;
            match block.terminator {
                Terminator::Goto(target) => current = target,
                Terminator::Branch {
                    condition,
                    then_block,
                    else_block,
                } => {
                    let value =
                        self.eval_operand(function_id, current, block.origin, condition, &frame)?;
                    current = match value {
                        RuntimeValue::Bool(true) => then_block,
                        RuntimeValue::Bool(false) => else_block,
                        RuntimeValue::Int(value) if value != 0 => then_block,
                        RuntimeValue::Int(_) => else_block,
                        other => {
                            return Err(self.error(
                                Some(function_id),
                                Some(current),
                                Some(block.origin),
                                InterpreterErrorKind::InvalidCondition(other.kind()),
                            ));
                        }
                    };
                }
                Terminator::SwitchEnum {
                    subject,
                    aggregate,
                    targets,
                } => {
                    let value =
                        self.eval_operand(function_id, current, block.origin, subject, &frame)?;
                    let RuntimeValue::Nominal(id) = value else {
                        return Err(self.error(
                            Some(function_id),
                            Some(current),
                            Some(block.origin),
                            InterpreterErrorKind::InvalidAggregateProjection,
                        ));
                    };
                    let HeapNode::Nominal {
                        aggregate: actual_aggregate,
                        variant: Some(variant),
                        ..
                    } = &self.heap[id.0 as usize]
                    else {
                        return Err(self.error(
                            Some(function_id),
                            Some(current),
                            Some(block.origin),
                            InterpreterErrorKind::InvalidAggregateProjection,
                        ));
                    };
                    if *actual_aggregate != aggregate {
                        return Err(self.error(
                            Some(function_id),
                            Some(current),
                            Some(block.origin),
                            InterpreterErrorKind::InvalidAggregateProjection,
                        ));
                    }
                    let ordinal = self
                        .program
                        .variant(*variant)
                        .expect("verified enum values reference a variant descriptor")
                        .ordinal as usize;
                    current = self.program.switch_targets(targets)[ordinal];
                }
                Terminator::Return(value) => {
                    let value = value
                        .map(|value| {
                            self.eval_operand_moved(
                                function_id,
                                current,
                                block.origin,
                                value,
                                &mut frame,
                            )
                        })
                        .transpose()?
                        .unwrap_or(RuntimeValue::Void);
                    self.writeback_captures(function_id, capture_cell, &mut frame)?;
                    // Cell death at function exit: every slot that still
                    // owns a heap reference releases it; moved-out slots
                    // are already empty and emit nothing (move-out).
                    if self.arc.is_some() {
                        for &local in self.program.function_locals(&function) {
                            if let Some(old) = frame.take(local) {
                                self.drop_reference(
                                    &old,
                                    Some(function_id),
                                    None,
                                    Some(block.origin),
                                )?;
                            }
                        }
                    }
                    self.memory.pop_stack_frame(depth);
                    return Ok(value);
                }
                Terminator::Unreachable => {
                    return Err(self.error(
                        Some(function_id),
                        Some(current),
                        Some(block.origin),
                        InterpreterErrorKind::ReachedUnreachable,
                    ));
                }
            }
        }
    }

    /// Persist the closure's capture slots into its heap node. The capture
    /// frame slots are the first `captures.len()` parameters of the
    /// closure function; everything after them belongs to the call.
    /// Under ARC the frame's reference moves into the cell (the cell's
    /// old value is released first); if the body moved the capture out,
    /// the frame slot is empty and the cell keeps its own reference.
    pub(super) fn writeback_captures(
        &mut self,
        function_id: MirFunctionId,
        capture_cell: Option<HeapId>,
        frame: &mut Frame,
    ) -> Result<(), InterpreterError> {
        let Some(cell) = capture_cell else {
            return Ok(());
        };
        let Some(function) = self.program.function(function_id).copied() else {
            return Ok(());
        };
        let parameters = self.program.function_parameters(&function);
        if self.arc.is_some() {
            let node = &self.heap[cell.0 as usize];
            let HeapNode::Closure { captures, .. } = node else {
                unreachable!("closure cells reference closure heap nodes");
            };
            let taken: Vec<Option<RuntimeValue>> = parameters
                .iter()
                .take(captures.len())
                .map(|parameter| frame.take(*parameter))
                .collect();
            let old: Vec<RuntimeValue> = taken
                .iter()
                .enumerate()
                .filter(|(_, value)| value.is_some())
                .map(|(position, _)| captures[position].clone())
                .collect();
            for value in &old {
                self.drop_reference(value, None, None, None)?;
            }
            let node = &mut self.heap[cell.0 as usize];
            if let HeapNode::Closure { captures, .. } = node {
                for (position, value) in taken.iter().enumerate() {
                    if let Some(value) = value {
                        captures[position] = value.clone();
                    }
                }
            }
            return Ok(());
        }
        let HeapNode::Closure { captures, .. } = &mut self.heap[cell.0 as usize] else {
            unreachable!("closure cells reference closure heap nodes");
        };
        for (slot, parameter) in captures.iter_mut().zip(parameters.iter()) {
            if let Some(value) = frame.get(*parameter) {
                *slot = value.clone();
            }
        }
        Ok(())
    }

    pub(super) fn eval_rvalue(
        &mut self,
        site: (MirFunctionId, BasicBlockId, OriginId),
        value: Rvalue,
        frame: &mut Frame,
        depth: usize,
        // The type of the local the value is produced into; recorded on
        // heap allocations so the pinned set resolves per node.
        produced: Option<TypeId>,
    ) -> Result<RuntimeValue, InterpreterError> {
        let (function, block, origin) = site;
        match value {
            Rvalue::Use(operand) => {
                let value = self.eval_operand(function, block, origin, operand, frame)?;
                // A read that creates a new owner retains; the source
                // keeps its own reference.
                if self.arc.is_some()
                    && matches!(operand, Operand::Copy(_))
                    && owns_heap_refs(&value)
                {
                    self.retain_owned(function, Some(block), Some(origin), &value)?;
                }
                Ok(value)
            }
            Rvalue::Unary { operator, operand } => {
                let value = self.eval_operand_borrowed(function, block, origin, operand, frame)?;
                self.eval_unary(function, block, origin, operator, value)
            }
            Rvalue::Binary {
                left,
                operator,
                right,
            } => {
                let left = self.eval_operand_borrowed(function, block, origin, left, frame)?;
                let right = self.eval_operand_borrowed(function, block, origin, right, frame)?;
                self.eval_binary(function, block, origin, operator, left, right)
            }
            Rvalue::Tuple(operands) => {
                // Elements move into the inline tuple.
                let mut values = Vec::new();
                for operand in self.program.operands(operands) {
                    values.push(self.eval_operand_moved(function, block, origin, *operand, frame)?);
                }
                self.reserve_elements(function, Some(block), origin, values.len())?;
                Ok(RuntimeValue::Tuple(values))
            }
            Rvalue::List(operands) => {
                // Elements move into the list node.
                let mut values = Vec::new();
                for operand in self.program.operands(operands) {
                    values.push(self.eval_operand_moved(function, block, origin, *operand, frame)?);
                }
                self.reserve_elements(function, Some(block), origin, values.len())?;
                let id = self.allocate_heap(
                    function,
                    Some(block),
                    origin,
                    HeapNode::List(values),
                    produced,
                )?;
                Ok(RuntimeValue::List(id))
            }
            Rvalue::ConstructStruct { aggregate, fields } => {
                // Fields move into the nominal node.
                let mut values = Vec::new();
                for operand in self.program.operands(fields) {
                    values.push(self.eval_operand_moved(function, block, origin, *operand, frame)?);
                }
                self.reserve_elements(function, Some(block), origin, values.len())?;
                let id = self.allocate_heap(
                    function,
                    Some(block),
                    origin,
                    HeapNode::Nominal {
                        aggregate,
                        variant: None,
                        fields: values,
                    },
                    produced,
                )?;
                Ok(RuntimeValue::Nominal(id))
            }
            Rvalue::ConstructVariant {
                aggregate,
                variant,
                fields,
            } => {
                // Fields move into the nominal node.
                let mut values = Vec::new();
                for operand in self.program.operands(fields) {
                    values.push(self.eval_operand_moved(function, block, origin, *operand, frame)?);
                }
                self.reserve_elements(function, Some(block), origin, values.len())?;
                let id = self.allocate_heap(
                    function,
                    Some(block),
                    origin,
                    HeapNode::Nominal {
                        aggregate,
                        variant: Some(variant),
                        fields: values,
                    },
                    produced,
                )?;
                Ok(RuntimeValue::Nominal(id))
            }
            Rvalue::Load(place) => {
                let value = self.load_place(function, block, origin, place, frame)?;
                // A field read creates a new reference; the container
                // keeps its own.
                if self.arc.is_some() && owns_heap_refs(&value) {
                    self.retain_owned(function, Some(block), Some(origin), &value)?;
                }
                Ok(value)
            }
            Rvalue::ListLen(list) => {
                let list = self.eval_operand(function, block, origin, list, frame)?;
                let RuntimeValue::List(id) = list else {
                    return Err(self.error(
                        Some(function),
                        Some(block),
                        Some(origin),
                        InterpreterErrorKind::InvalidListProjection,
                    ));
                };
                let HeapNode::List(values) = &self.heap[id.0 as usize] else {
                    unreachable!("list handles reference list heap nodes")
                };
                Ok(RuntimeValue::Int(values.len() as i64))
            }
            Rvalue::Call { callee, arguments } => {
                // The callee operand is an indirection: invoking a
                // closure never consumes it.
                let callee = self.eval_operand(function, block, origin, callee, frame)?;
                // User-call arguments are borrowed transfers: the callee's
                // parameter frame gains an owned reference while a source
                // local keeps its reference. This is the same contract used
                // by both native and WASM code generation. A string literal's
                // evaluation already creates the reader reference that moves
                // into the parameter, so only local copies retain here.
                let mut argument_values = Vec::new();
                for operand in self.program.operands(arguments) {
                    let value = self.eval_operand(function, block, origin, *operand, frame)?;
                    if self.arc.is_some()
                        && matches!(operand, Operand::Copy(_))
                        && owns_heap_refs(&value)
                    {
                        self.retain_owned(function, Some(block), Some(origin), &value)?;
                    }
                    argument_values.push(value);
                }
                match callee {
                    RuntimeValue::Function(target) => {
                        let is_async = self
                            .program
                            .function(target)
                            .is_some_and(|function| function.kind == crate::MirFunctionKind::Async);
                        if is_async {
                            // Async calls yield a task handle; the task runs
                            // lazily, depth-first, when awaited or drained.
                            self.reserve_elements(
                                function,
                                Some(block),
                                origin,
                                argument_values.len(),
                            )?;
                            let id = self.allocate_heap(
                                function,
                                Some(block),
                                origin,
                                HeapNode::Task {
                                    function: target,
                                    arguments: argument_values,
                                    closure: None,
                                    result: None,
                                },
                                produced,
                            )?;
                            self.mark_task_node(id, target);
                            Ok(RuntimeValue::Task(id))
                        } else {
                            self.execute_function(target, &argument_values, depth + 1, None)
                        }
                    }
                    RuntimeValue::Closure(id) => {
                        let HeapNode::Closure {
                            function: target,
                            captures,
                        } = self.heap[id.0 as usize].clone()
                        else {
                            unreachable!("closure handles reference closure heap nodes")
                        };
                        let mut all = captures;
                        // The capture frame slots temporarily own the
                        // references; writeback moves them back.
                        if self.arc.is_some() {
                            for capture in &all {
                                self.retain_owned(function, Some(block), Some(origin), capture)?;
                            }
                        }
                        all.extend(argument_values);
                        self.execute_function(target, &all, depth + 1, Some(id))
                    }
                    other => Err(self.error(
                        Some(function),
                        Some(block),
                        Some(origin),
                        InterpreterErrorKind::InvalidCallee(other.kind()),
                    )),
                }
            }
            Rvalue::ExternalCall {
                function: ext_id,
                arguments,
            } => {
                let ext_name = self
                    .program
                    .external_function(ext_id)
                    .map(|f| f.name.as_str())
                    .unwrap_or("");
                if matches!(
                    ext_name,
                    "malloc"
                        | "calloc"
                        | "realloc"
                        | "free"
                        | "memcpy"
                        | "memmove"
                        | "memset"
                        | "memcmp"
                        | "strlen"
                        | "abs"
                        | "labs"
                ) {
                    let arg_vals = self.eval_operands(function, block, origin, arguments, frame)?;
                    let arg_int = |idx: usize| -> i64 {
                        match arg_vals.get(idx) {
                            Some(RuntimeValue::Int(v)) => *v,
                            _ => 0,
                        }
                    };
                    let map_mem_err = |kind: InterpreterErrorKind| InterpreterError {
                        function: Some(function),
                        block: Some(block),
                        origin: Some(origin),
                        kind,
                    };
                    match ext_name {
                        "malloc" => {
                            let sz = usize::try_from(arg_int(0)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative malloc size",
                                ))
                            })?;
                            let ptr = self.memory.alloc_heap(sz, false).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(ptr))
                        }
                        "calloc" => {
                            let n = usize::try_from(arg_int(0)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative calloc count",
                                ))
                            })?;
                            let sz = usize::try_from(arg_int(1)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative calloc size",
                                ))
                            })?;
                            let total = n.checked_mul(sz).ok_or_else(|| {
                                map_mem_err(InterpreterErrorKind::IntegerOverflow)
                            })?;
                            let ptr = self.memory.alloc_heap(total, true).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(ptr))
                        }
                        "realloc" => {
                            let ptr = arg_int(0) as u64;
                            let sz = usize::try_from(arg_int(1)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative realloc size",
                                ))
                            })?;
                            let new_ptr = self.memory.realloc_heap(ptr, sz).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(new_ptr))
                        }
                        "free" => {
                            self.memory
                                .free_heap(arg_int(0) as u64)
                                .map_err(map_mem_err)?;
                            Ok(RuntimeValue::Void)
                        }
                        "memcpy" => {
                            let dst = arg_int(0) as u64;
                            let src = arg_int(1) as u64;
                            let n = usize::try_from(arg_int(2)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative memcpy size",
                                ))
                            })?;
                            self.memory
                                .memcpy(dst, src, n, false)
                                .map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(dst as i64))
                        }
                        "memmove" => {
                            let dst = arg_int(0) as u64;
                            let src = arg_int(1) as u64;
                            let n = usize::try_from(arg_int(2)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative memmove size",
                                ))
                            })?;
                            self.memory.memcpy(dst, src, n, true).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(dst as i64))
                        }
                        "memset" => {
                            let dst = arg_int(0) as u64;
                            let val = arg_int(1) as u8;
                            let n = usize::try_from(arg_int(2)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative memset size",
                                ))
                            })?;
                            self.memory.memset(dst, val, n).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(dst as i64))
                        }
                        "memcmp" => {
                            let a = arg_int(0) as u64;
                            let b = arg_int(1) as u64;
                            let n = usize::try_from(arg_int(2)).map_err(|_| {
                                map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "negative memcmp size",
                                ))
                            })?;
                            let cmp = self.memory.memcmp(a, b, n).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(i64::from(cmp)))
                        }
                        "strlen" => {
                            let len = self.memory.strlen(arg_int(0) as u64).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(len as i64))
                        }
                        "abs" | "labs" => {
                            let x = arg_int(0);
                            if self.strict.check_arith_overflow && x == i64::MIN {
                                return Err(map_mem_err(InterpreterErrorKind::IntegerOverflow));
                            }
                            Ok(RuntimeValue::Int(x.wrapping_abs()))
                        }
                        _ => unreachable!(),
                    }
                } else {
                    Err(self.error(
                        Some(function),
                        Some(block),
                        Some(origin),
                        InterpreterErrorKind::UnsupportedExternalCall,
                    ))
                }
            }
            Rvalue::Builtin { builtin, arguments } => {
                // The builtin half of the call contract: value arguments
                // that a builtin stores move; receivers and indices are
                // plain reads. A string literal read in a read-only
                // position gains a reader reference that the read does
                // not store, so it is released after the builtin.
                let operands = self.program.operands(arguments).to_vec();
                let mut argument_values = Vec::new();
                for (position, operand) in operands.iter().enumerate() {
                    if self.arc.is_some() && self.builtin_moves_value(builtin, position) {
                        argument_values.push(
                            self.eval_operand_moved(function, block, origin, *operand, frame)?,
                        );
                    } else {
                        let value = self.eval_operand(function, block, origin, *operand, frame)?;
                        if self.arc.is_some()
                            && matches!(operand, Operand::Constant(Constant::String { .. }))
                        {
                            // The read is a borrow of the interned
                            // literal: release the reader reference.
                            self.drop_reference(&value, Some(function), Some(block), Some(origin))?;
                        }
                        argument_values.push(value);
                    }
                }
                self.eval_builtin(function, block, origin, builtin, &argument_values, produced)
            }
            Rvalue::MakeClosure {
                function: target,
                captures,
            } => {
                let captures = self.eval_operands(function, block, origin, captures, frame)?;
                // The closure node retains each capture; the source
                // slots keep their own references (the 4C3B cell
                // semantics).
                if self.arc.is_some() {
                    for capture in &captures {
                        self.retain_owned(function, Some(block), Some(origin), capture)?;
                    }
                }
                self.reserve_elements(function, Some(block), origin, captures.len())?;
                let id = self.allocate_heap(
                    function,
                    Some(block),
                    origin,
                    HeapNode::Closure {
                        function: target,
                        captures,
                    },
                    produced,
                )?;
                Ok(RuntimeValue::Closure(id))
            }
            Rvalue::Cast { value, target } => {
                let evaluated = self.eval_operand(function, block, origin, value, frame)?;
                match (evaluated, self.types.kind(target)) {
                    (RuntimeValue::Int(v), TypeKind::Primitive(PrimitiveType::Float)) => {
                        Ok(RuntimeValue::FloatBits((v as f64).to_bits()))
                    }
                    (RuntimeValue::FloatBits(bits), TypeKind::Primitive(p))
                        if !matches!(
                            p,
                            PrimitiveType::Float | PrimitiveType::Void | PrimitiveType::String
                        ) =>
                    {
                        let f = f64::from_bits(bits);
                        if self.strict.check_value_validity
                            && (!f.is_finite()
                                || f < (i64::MIN as f64)
                                || f >= 9223372036854775808.0)
                        {
                            return Err(self.error(
                                Some(function),
                                Some(block),
                                Some(origin),
                                InterpreterErrorKind::InvalidFloatToIntCast,
                            ));
                        }
                        Ok(RuntimeValue::Int(f as i64))
                    }
                    (RuntimeValue::Int(v), TypeKind::Primitive(PrimitiveType::Bool)) => {
                        Ok(RuntimeValue::Bool(v != 0))
                    }
                    (RuntimeValue::Bool(b), _) => Ok(RuntimeValue::Int(i64::from(b))),
                    (RuntimeValue::Char(c), _) => Ok(RuntimeValue::Int(i64::from(c as u32))),
                    (RuntimeValue::Int(v), TypeKind::Primitive(PrimitiveType::Char)) => {
                        if self.strict.check_value_validity {
                            let Some(code) = u32::try_from(v).ok().and_then(char::from_u32) else {
                                return Err(self.error(
                                    Some(function),
                                    Some(block),
                                    Some(origin),
                                    InterpreterErrorKind::InvalidCharValue { codepoint: v },
                                ));
                            };
                            Ok(RuntimeValue::Char(code))
                        } else {
                            Ok(RuntimeValue::Char(char::from_u32(v as u32).unwrap_or('\0')))
                        }
                    }
                    (other, _) => Ok(other),
                }
            }
            Rvalue::Intrinsic {
                intrinsic,
                type_argument,
                arguments,
            } => {
                use crate::KernelIntrinsic as KI;
                let arg_vals = self.eval_operands(function, block, origin, arguments, frame)?;
                let arg_int = |idx: usize| -> i64 {
                    match arg_vals.get(idx) {
                        Some(RuntimeValue::Int(v)) => *v,
                        Some(RuntimeValue::Bool(b)) => i64::from(*b),
                        Some(RuntimeValue::Char(c)) => i64::from(*c as u32),
                        _ => 0,
                    }
                };
                let arg_f64 = |idx: usize| -> f64 {
                    match arg_vals.get(idx) {
                        Some(RuntimeValue::FloatBits(bits)) => f64::from_bits(*bits),
                        _ => 0.0,
                    }
                };
                let map_mem_err = |kind: InterpreterErrorKind| InterpreterError {
                    function: Some(function),
                    block: Some(block),
                    origin: Some(origin),
                    kind,
                };
                match intrinsic {
                    KI::SizeOf | KI::AlignOf => {
                        let (sz, al) = type_argument.map_or((8_i64, 8_i64), |ty| {
                            let (s, a) = static_type_size_align(self.program, self.types, ty);
                            (i64::from(s), i64::from(a))
                        });
                        Ok(RuntimeValue::Int(if intrinsic == KI::SizeOf {
                            sz
                        } else {
                            al
                        }))
                    }
                    KI::PtrNull => Ok(RuntimeValue::Int(0)),
                    KI::PtrIsNull => {
                        let is_null = matches!(arg_vals.first(), Some(RuntimeValue::Int(0)));
                        Ok(RuntimeValue::Bool(is_null))
                    }
                    KI::PtrOffset => {
                        let base = arg_int(0) as u64;
                        let count = arg_int(1);
                        let elem_size = type_argument.map_or(1_i64, |ty| {
                            i64::from(static_type_size_align(self.program, self.types, ty).0)
                        });
                        let byte_delta = count
                            .checked_mul(elem_size)
                            .ok_or_else(|| map_mem_err(InterpreterErrorKind::IntegerOverflow))?;
                        if self.strict.miri_memory {
                            let next = self
                                .memory
                                .offset_ptr(base, byte_delta)
                                .map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(next as i64))
                        } else {
                            Ok(RuntimeValue::Int((base as i64).wrapping_add(byte_delta)))
                        }
                    }
                    KI::PtrAdd => {
                        let base = arg_int(0) as u64;
                        let off = arg_int(1);
                        if self.strict.miri_memory {
                            let next = self.memory.offset_ptr(base, off).map_err(map_mem_err)?;
                            Ok(RuntimeValue::Int(next as i64))
                        } else {
                            Ok(RuntimeValue::Int((base as i64).wrapping_add(off)))
                        }
                    }
                    KI::PtrRead => {
                        let addr = arg_int(0) as u64;
                        let read_ty = type_argument.or(produced);
                        let (width, align, signed, is_float, is_bool, is_char) =
                            read_ty.map_or((8usize, 8usize, true, false, false, false), |ty| {
                                match self.types.kind(ty) {
                                    TypeKind::Primitive(PrimitiveType::Bool) => {
                                        (1, 1, false, false, true, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::U8) => {
                                        (1, 1, false, false, false, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::I8) => {
                                        (1, 1, true, false, false, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::U16) => {
                                        (2, 2, false, false, false, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::I16) => {
                                        (2, 2, true, false, false, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::U32) => {
                                        (4, 4, false, false, false, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::I32) => {
                                        (4, 4, true, false, false, false)
                                    }
                                    TypeKind::Primitive(PrimitiveType::Char) => {
                                        (4, 4, false, false, false, true)
                                    }
                                    TypeKind::Primitive(PrimitiveType::Float) => {
                                        (8, 8, false, true, false, false)
                                    }
                                    _ => (8, 8, true, false, false, false),
                                }
                            });
                        let check_align = if self.strict.miri_memory { align } else { 1 };
                        let raw = self
                            .memory
                            .read_scalar_le(addr, width, check_align, signed)
                            .map_err(map_mem_err)?;
                        if is_float {
                            Ok(RuntimeValue::FloatBits(raw as u64))
                        } else if is_bool {
                            if self.strict.check_value_validity && raw != 0 && raw != 1 {
                                return Err(map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                    "invalid boolean byte representation in memory",
                                )));
                            }
                            Ok(RuntimeValue::Bool(raw != 0))
                        } else if is_char {
                            let ch = u32::try_from(raw).ok().and_then(char::from_u32);
                            match ch {
                                Some(c) => Ok(RuntimeValue::Char(c)),
                                None if self.strict.check_value_validity => {
                                    Err(map_mem_err(InterpreterErrorKind::InvalidCharValue {
                                        codepoint: raw,
                                    }))
                                }
                                None => Ok(RuntimeValue::Char('\0')),
                            }
                        } else {
                            Ok(RuntimeValue::Int(raw))
                        }
                    }
                    KI::PtrWrite => {
                        let addr = arg_int(0) as u64;
                        let write_ty = type_argument;
                        let (width, align) = write_ty.map_or((8usize, 8usize), |ty| {
                            let (s, a) = type_size_align_primitive(self.types, ty);
                            (s as usize, a as usize)
                        });
                        let check_align = if self.strict.miri_memory { align } else { 1 };
                        let raw = match arg_vals.get(1) {
                            Some(RuntimeValue::FloatBits(bits)) => *bits as i64,
                            _ => arg_int(1),
                        };
                        self.memory
                            .write_scalar_le(addr, width, check_align, raw)
                            .map_err(map_mem_err)?;
                        Ok(RuntimeValue::Void)
                    }
                    KI::MmioRead8 | KI::MmioRead16 | KI::MmioRead32 | KI::MmioRead64 => {
                        let addr = arg_int(0) as u64;
                        let width = match intrinsic {
                            KI::MmioRead8 => 1,
                            KI::MmioRead16 => 2,
                            KI::MmioRead32 => 4,
                            _ => 8,
                        };
                        let align = if self.strict.miri_memory { width } else { 1 };
                        let val = self
                            .memory
                            .read_scalar_le(addr, width, align, false)
                            .map_err(map_mem_err)?;
                        Ok(RuntimeValue::Int(val))
                    }
                    KI::MmioWrite8 | KI::MmioWrite16 | KI::MmioWrite32 | KI::MmioWrite64 => {
                        let addr = arg_int(0) as u64;
                        let width = match intrinsic {
                            KI::MmioWrite8 => 1,
                            KI::MmioWrite16 => 2,
                            KI::MmioWrite32 => 4,
                            _ => 8,
                        };
                        let align = if self.strict.miri_memory { width } else { 1 };
                        self.memory
                            .write_scalar_le(addr, width, align, arg_int(1))
                            .map_err(map_mem_err)?;
                        Ok(RuntimeValue::Void)
                    }
                    KI::StackAlloc => {
                        let size = usize::try_from(arg_int(0)).map_err(|_| {
                            map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                "negative stack_alloc size",
                            ))
                        })?;
                        let ptr = self.memory.alloc_stack(size, depth).map_err(map_mem_err)?;
                        Ok(RuntimeValue::Int(ptr))
                    }
                    KI::StaticZeroBuf => {
                        let id = arg_int(0);
                        let size = usize::try_from(arg_int(1)).map_err(|_| {
                            map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                "negative static_zero_buf size",
                            ))
                        })?;
                        let ptr = self.memory.static_zero_buf(id, size).map_err(map_mem_err)?;
                        Ok(RuntimeValue::Int(ptr))
                    }
                    KI::MemcpyRaw => {
                        let dst = arg_int(0) as u64;
                        let src = arg_int(1) as u64;
                        let len = usize::try_from(arg_int(2)).map_err(|_| {
                            map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                "negative memcpy_raw length",
                            ))
                        })?;
                        self.memory
                            .memcpy(dst, src, len, false)
                            .map_err(map_mem_err)?;
                        Ok(RuntimeValue::Void)
                    }
                    KI::MemmoveRaw => {
                        let dst = arg_int(0) as u64;
                        let src = arg_int(1) as u64;
                        let len = usize::try_from(arg_int(2)).map_err(|_| {
                            map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                "negative memmove_raw length",
                            ))
                        })?;
                        self.memory
                            .memcpy(dst, src, len, true)
                            .map_err(map_mem_err)?;
                        Ok(RuntimeValue::Void)
                    }
                    KI::MemsetRaw => {
                        let dst = arg_int(0) as u64;
                        let byte = arg_int(1) as u8;
                        let len = usize::try_from(arg_int(2)).map_err(|_| {
                            map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                "negative memset_raw length",
                            ))
                        })?;
                        self.memory.memset(dst, byte, len).map_err(map_mem_err)?;
                        Ok(RuntimeValue::Void)
                    }
                    KI::MemcmpRaw => {
                        let a = arg_int(0) as u64;
                        let b = arg_int(1) as u64;
                        let len = usize::try_from(arg_int(2)).map_err(|_| {
                            map_mem_err(InterpreterErrorKind::UndefinedBehavior(
                                "negative memcmp_raw length",
                            ))
                        })?;
                        let cmp = self.memory.memcmp(a, b, len).map_err(map_mem_err)?;
                        Ok(RuntimeValue::Int(i64::from(cmp)))
                    }
                    KI::BitcastI64F64 => Ok(RuntimeValue::FloatBits(arg_int(0) as u64)),
                    KI::BitcastF64I64 => Ok(RuntimeValue::Int(arg_f64(0).to_bits() as i64)),
                    KI::F32BitsToF64 => {
                        let f = f32::from_bits(arg_int(0) as u32);
                        Ok(RuntimeValue::FloatBits(f64::from(f).to_bits()))
                    }
                    KI::F64ToF32Bits => {
                        let f = arg_f64(0) as f32;
                        Ok(RuntimeValue::Int(i64::from(f.to_bits())))
                    }
                    KI::Ctlz64 => Ok(RuntimeValue::Int(i64::from(
                        (arg_int(0) as u64).leading_zeros(),
                    ))),
                    KI::Cttz64 => Ok(RuntimeValue::Int(i64::from(
                        (arg_int(0) as u64).trailing_zeros(),
                    ))),
                    KI::Ctpop64 => Ok(RuntimeValue::Int(i64::from(
                        (arg_int(0) as u64).count_ones(),
                    ))),
                    KI::Bswap16Raw => Ok(RuntimeValue::Int(i64::from(
                        (arg_int(0) as u16).swap_bytes(),
                    ))),
                    KI::Bswap32Raw => Ok(RuntimeValue::Int(i64::from(
                        (arg_int(0) as u32).swap_bytes(),
                    ))),
                    KI::Bswap64Raw => {
                        Ok(RuntimeValue::Int((arg_int(0) as u64).swap_bytes() as i64))
                    }
                    KI::Fshl32Raw => {
                        let a = arg_int(0) as u32;
                        let b = arg_int(1) as u32;
                        let c = (arg_int(2) as u32) & 31;
                        let res = if c == 0 {
                            a
                        } else {
                            (a << c) | (b >> (32 - c))
                        };
                        Ok(RuntimeValue::Int(i64::from(res)))
                    }
                    KI::Fshr32Raw => {
                        let a = arg_int(0) as u32;
                        let b = arg_int(1) as u32;
                        let c = (arg_int(2) as u32) & 31;
                        let res = if c == 0 {
                            b
                        } else {
                            (a << (32 - c)) | (b >> c)
                        };
                        Ok(RuntimeValue::Int(i64::from(res)))
                    }
                    KI::Fshl64Raw => {
                        let a = arg_int(0) as u64;
                        let b = arg_int(1) as u64;
                        let c = (arg_int(2) as u32) & 63;
                        let res = if c == 0 {
                            a
                        } else {
                            (a << c) | (b >> (64 - c))
                        };
                        Ok(RuntimeValue::Int(res as i64))
                    }
                    KI::Fshr64Raw => {
                        let a = arg_int(0) as u64;
                        let b = arg_int(1) as u64;
                        let c = (arg_int(2) as u32) & 63;
                        let res = if c == 0 {
                            b
                        } else {
                            (a << (64 - c)) | (b >> c)
                        };
                        Ok(RuntimeValue::Int(res as i64))
                    }
                    KI::Smin64 => Ok(RuntimeValue::Int(arg_int(0).min(arg_int(1)))),
                    KI::Smax64 => Ok(RuntimeValue::Int(arg_int(0).max(arg_int(1)))),
                    KI::Umin64 => Ok(RuntimeValue::Int(
                        (arg_int(0) as u64).min(arg_int(1) as u64) as i64,
                    )),
                    KI::Umax64 => Ok(RuntimeValue::Int(
                        (arg_int(0) as u64).max(arg_int(1) as u64) as i64,
                    )),
                    KI::Iabs64 => {
                        let x = arg_int(0);
                        if self.strict.check_arith_overflow && x == i64::MIN {
                            return Err(map_mem_err(InterpreterErrorKind::IntegerOverflow));
                        }
                        Ok(RuntimeValue::Int(x.wrapping_abs()))
                    }
                    KI::UncheckedSdiv => {
                        let a = arg_int(0);
                        let b = arg_int(1);
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        if self.strict.check_div_overflow && a == i64::MIN && b == -1 {
                            return Err(map_mem_err(InterpreterErrorKind::IntegerOverflow));
                        }
                        Ok(RuntimeValue::Int(a.wrapping_div(b)))
                    }
                    KI::UncheckedUdiv => {
                        let a = arg_int(0) as u64;
                        let b = arg_int(1) as u64;
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        Ok(RuntimeValue::Int((a / b) as i64))
                    }
                    KI::UncheckedSrem => {
                        let a = arg_int(0);
                        let b = arg_int(1);
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        if self.strict.check_div_overflow && a == i64::MIN && b == -1 {
                            return Err(map_mem_err(InterpreterErrorKind::IntegerOverflow));
                        }
                        Ok(RuntimeValue::Int(a.wrapping_rem(b)))
                    }
                    KI::UncheckedUrem => {
                        let a = arg_int(0) as u64;
                        let b = arg_int(1) as u64;
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        Ok(RuntimeValue::Int((a % b) as i64))
                    }
                    KI::UncheckedSdiv32 => {
                        let a = arg_int(0) as i32;
                        let b = arg_int(1) as i32;
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        if self.strict.check_div_overflow && a == i32::MIN && b == -1 {
                            return Err(map_mem_err(InterpreterErrorKind::IntegerOverflow));
                        }
                        Ok(RuntimeValue::Int(i64::from(a.wrapping_div(b))))
                    }
                    KI::UncheckedUdiv32 => {
                        let a = arg_int(0) as u32;
                        let b = arg_int(1) as u32;
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        Ok(RuntimeValue::Int(i64::from(a / b)))
                    }
                    KI::UncheckedSrem32 => {
                        let a = arg_int(0) as i32;
                        let b = arg_int(1) as i32;
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        if self.strict.check_div_overflow && a == i32::MIN && b == -1 {
                            return Err(map_mem_err(InterpreterErrorKind::IntegerOverflow));
                        }
                        Ok(RuntimeValue::Int(i64::from(a.wrapping_rem(b))))
                    }
                    KI::UncheckedUrem32 => {
                        let a = arg_int(0) as u32;
                        let b = arg_int(1) as u32;
                        if b == 0 {
                            return Err(map_mem_err(InterpreterErrorKind::DivisionByZero));
                        }
                        Ok(RuntimeValue::Int(i64::from(a % b)))
                    }
                    KI::SqrtF64 => Ok(RuntimeValue::FloatBits(arg_f64(0).sqrt().to_bits())),
                    KI::FloorF64 => Ok(RuntimeValue::FloatBits(arg_f64(0).floor().to_bits())),
                    KI::CeilF64 => Ok(RuntimeValue::FloatBits(arg_f64(0).ceil().to_bits())),
                    KI::FabsF64 => Ok(RuntimeValue::FloatBits(arg_f64(0).abs().to_bits())),
                    KI::FmaF64 => Ok(RuntimeValue::FloatBits(
                        arg_f64(0).mul_add(arg_f64(1), arg_f64(2)).to_bits(),
                    )),
                    KI::MemoryBarrier => Ok(RuntimeValue::Void),
                    KI::SetNew
                    | KI::SetAdd
                    | KI::SetHas
                    | KI::SetRemove
                    | KI::SetAddStr
                    | KI::SetHasStr
                    | KI::SetRemoveStr
                    | KI::SetLen
                    | KI::SetClear
                    | KI::SetFree
                    | KI::SetUnion
                    | KI::SetIntersect
                    | KI::DequeNew
                    | KI::DequePushBack
                    | KI::DequePushFront
                    | KI::DequePopBack
                    | KI::DequePopFront
                    | KI::DequePeekFront
                    | KI::DequePeekBack
                    | KI::DequeGet
                    | KI::DequeLen
                    | KI::DequeClear
                    | KI::DequeFree => self
                        .eval_collection_intrinsic(function, block, origin, intrinsic, &arg_vals),
                    _ => Err(self.error(
                        Some(function),
                        Some(block),
                        Some(origin),
                        InterpreterErrorKind::UnsupportedBuiltin,
                    )),
                }
            }
            Rvalue::Await(operand) => {
                // The task handle is a receiver: repeated awaits are
                // legal and the handle stays alive.
                let value = self.eval_operand(function, block, origin, operand, frame)?;
                let RuntimeValue::Task(id) = value else {
                    return Err(self.error(
                        Some(function),
                        Some(block),
                        Some(origin),
                        InterpreterErrorKind::InvalidAwaitTarget(value.kind()),
                    ));
                };
                self.run_task(id, function, block, origin, depth)?;
                let value = match &self.heap[id.0 as usize] {
                    HeapNode::Task {
                        result: Some(value),
                        ..
                    } => value.clone(),
                    _ => {
                        return Err(self.error(
                            Some(function),
                            Some(block),
                            Some(origin),
                            InterpreterErrorKind::InvalidTaskProjection,
                        ));
                    }
                };
                self.reserve_runtime_clone(function, Some(block), origin, &value)?;
                // The task keeps its result; the awaiter gains one.
                if self.arc.is_some() && owns_heap_refs(&value) {
                    self.retain_owned(function, Some(block), Some(origin), &value)?;
                }
                Ok(value)
            }
            Rvalue::Spawn(operand) => {
                // The closure operand is a receiver; the task node
                // retains the closure back-reference and the captures it
                // stores, then the internal handle is dropped when the
                // statement completes.
                let value = self.eval_operand(function, block, origin, operand, frame)?;
                let (target, arguments, closure) = match value {
                    RuntimeValue::Closure(id) => {
                        let HeapNode::Closure {
                            function: target,
                            captures,
                        } = self.heap[id.0 as usize].clone()
                        else {
                            unreachable!("closure handles reference closure heap nodes")
                        };
                        (target, captures, Some(id))
                    }
                    RuntimeValue::Function(target) => (target, Vec::new(), None),
                    other => {
                        return Err(self.error(
                            Some(function),
                            Some(block),
                            Some(origin),
                            InterpreterErrorKind::InvalidCallee(other.kind()),
                        ));
                    }
                };
                if self.arc.is_some() {
                    if let Some(closure) = closure {
                        self.retain_value(
                            function,
                            Some(block),
                            Some(origin),
                            &RuntimeValue::Closure(closure),
                        )?;
                    }
                    for argument in &arguments {
                        self.retain_owned(function, Some(block), Some(origin), argument)?;
                    }
                }
                // Detached tasks execute eagerly and deterministically; the
                // spawned work happens before the spawn statement completes.
                let id = self.allocate_heap(
                    function,
                    Some(block),
                    origin,
                    HeapNode::Task {
                        function: target,
                        arguments,
                        closure,
                        result: None,
                    },
                    None,
                )?;
                self.mark_task_node(id, target);
                self.run_task(id, function, block, origin, depth)?;
                if self.arc.is_some() {
                    self.drop_reference(
                        &RuntimeValue::Task(id),
                        Some(function),
                        Some(block),
                        Some(origin),
                    )?;
                }
                Ok(RuntimeValue::Void)
            }
        }
    }

    pub(super) fn run_task(
        &mut self,
        id: HeapId,
        function: MirFunctionId,
        block: BasicBlockId,
        origin: OriginId,
        depth: usize,
    ) -> Result<(), InterpreterError> {
        // Awaiting an already-resolved task is a no-op.
        if let HeapNode::Task {
            result: Some(_), ..
        } = &self.heap[id.0 as usize]
        {
            return Ok(());
        }
        let (target, closure) = match &self.heap[id.0 as usize] {
            HeapNode::Task {
                function: target,
                closure,
                ..
            } => (*target, *closure),
            _ => {
                return Err(self.error(
                    Some(function),
                    Some(block),
                    Some(origin),
                    InterpreterErrorKind::InvalidTaskProjection,
                ));
            }
        };
        let arguments = if self.arc.is_some() {
            // The frame takes the node's argument references; the node
            // gives them up (they are released when the frame exits).
            let mut taken = Vec::new();
            if let HeapNode::Task {
                arguments: slot, ..
            } = &mut self.heap[id.0 as usize]
            {
                taken = std::mem::take(slot);
            }
            taken
        } else {
            let HeapNode::Task { arguments, .. } = &self.heap[id.0 as usize] else {
                unreachable!("task handles reference task heap nodes");
            };
            arguments.clone()
        };
        let value = self.execute_function(target, &arguments, depth + 1, closure)?;
        if let HeapNode::Task { result, .. } = &mut self.heap[id.0 as usize] {
            *result = Some(value);
        } else {
            unreachable!("task handles reference task heap nodes");
        }
        Ok(())
    }

    fn eval_collection_intrinsic(
        &mut self,
        function: MirFunctionId,
        block: BasicBlockId,
        origin: OriginId,
        intrinsic: crate::KernelIntrinsic,
        args: &[RuntimeValue],
    ) -> Result<RuntimeValue, InterpreterError> {
        let arg_int = |idx: usize| -> i64 {
            match args.get(idx) {
                Some(RuntimeValue::Int(v)) => *v,
                _ => 0,
            }
        };
        let arg_str = |idx: usize| -> Option<String> {
            match args.get(idx) {
                Some(RuntimeValue::String(id)) => match &self.heap[id.0 as usize] {
                    super::HeapNode::String(s) => Some(s.clone()),
                    _ => None,
                },
                _ => None,
            }
        };
        let map_col_err = |kind: InterpreterErrorKind| InterpreterError {
            function: Some(function),
            block: Some(block),
            origin: Some(origin),
            kind,
        };
        let strict = self.strict.check_collection_handles;
        use super::super::ExtSetKey;
        use crate::KernelIntrinsic as KI;
        Ok(match intrinsic {
            KI::SetNew => RuntimeValue::Int(self.ext_collections.alloc_set(Default::default())),
            KI::SetAdd => match self.ext_collections.check_set_mut(arg_int(0)) {
                Ok(s) => RuntimeValue::Bool(s.insert(ExtSetKey::Int(arg_int(1)))),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Bool(false),
            },
            KI::SetHas => match self.ext_collections.check_set(arg_int(0)) {
                Ok(s) => RuntimeValue::Bool(s.contains(&ExtSetKey::Int(arg_int(1)))),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Bool(false),
            },
            KI::SetRemove => match self.ext_collections.check_set_mut(arg_int(0)) {
                Ok(s) => RuntimeValue::Bool(s.remove(&ExtSetKey::Int(arg_int(1)))),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Bool(false),
            },
            KI::SetAddStr => {
                let key = arg_str(1);
                match self.ext_collections.check_set_mut(arg_int(0)) {
                    Ok(s) => RuntimeValue::Bool(key.is_some_and(|k| s.insert(ExtSetKey::Str(k)))),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => RuntimeValue::Bool(false),
                }
            }
            KI::SetHasStr => {
                let key = arg_str(1);
                match self.ext_collections.check_set(arg_int(0)) {
                    Ok(s) => {
                        RuntimeValue::Bool(key.is_some_and(|k| s.contains(&ExtSetKey::Str(k))))
                    }
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => RuntimeValue::Bool(false),
                }
            }
            KI::SetRemoveStr => {
                let key = arg_str(1);
                match self.ext_collections.check_set_mut(arg_int(0)) {
                    Ok(s) => RuntimeValue::Bool(key.is_some_and(|k| s.remove(&ExtSetKey::Str(k)))),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => RuntimeValue::Bool(false),
                }
            }
            KI::SetLen => match self.ext_collections.check_set(arg_int(0)) {
                Ok(s) => RuntimeValue::Int(s.len() as i64),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Int(0),
            },
            KI::SetClear => {
                match self.ext_collections.check_set_mut(arg_int(0)) {
                    Ok(s) => s.clear(),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => {}
                }
                RuntimeValue::Void
            }
            KI::SetFree => {
                if let Err(k) = self.ext_collections.free_set_checked(arg_int(0))
                    && strict
                {
                    return Err(map_col_err(k));
                }
                RuntimeValue::Void
            }
            KI::SetUnion => {
                let a = match self.ext_collections.check_set(arg_int(0)) {
                    Ok(sa) => sa.clone(),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => Default::default(),
                };
                let b = match self.ext_collections.check_set(arg_int(1)) {
                    Ok(sb) => sb.clone(),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => Default::default(),
                };
                let mut out = a;
                out.extend(b);
                RuntimeValue::Int(self.ext_collections.alloc_set(out))
            }
            KI::SetIntersect => {
                let a = match self.ext_collections.check_set(arg_int(0)) {
                    Ok(sa) => sa.clone(),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => Default::default(),
                };
                let b = match self.ext_collections.check_set(arg_int(1)) {
                    Ok(sb) => sb.clone(),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => Default::default(),
                };
                let out = a.intersection(&b).cloned().collect();
                RuntimeValue::Int(self.ext_collections.alloc_set(out))
            }
            KI::DequeNew => RuntimeValue::Int(self.ext_collections.alloc_deque()),
            KI::DequePushBack => {
                match self.ext_collections.check_deque_mut(arg_int(0)) {
                    Ok(dq) => dq.push_back(arg_int(1)),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => {}
                }
                RuntimeValue::Void
            }
            KI::DequePushFront => {
                match self.ext_collections.check_deque_mut(arg_int(0)) {
                    Ok(dq) => dq.push_front(arg_int(1)),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => {}
                }
                RuntimeValue::Void
            }
            KI::DequePopBack => match self.ext_collections.check_deque_mut(arg_int(0)) {
                Ok(dq) => RuntimeValue::Int(dq.pop_back().unwrap_or(0)),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Int(0),
            },
            KI::DequePopFront => match self.ext_collections.check_deque_mut(arg_int(0)) {
                Ok(dq) => RuntimeValue::Int(dq.pop_front().unwrap_or(0)),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Int(0),
            },
            KI::DequePeekFront => match self.ext_collections.check_deque(arg_int(0)) {
                Ok(dq) => RuntimeValue::Int(dq.front().copied().unwrap_or(0)),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Int(0),
            },
            KI::DequePeekBack => match self.ext_collections.check_deque(arg_int(0)) {
                Ok(dq) => RuntimeValue::Int(dq.back().copied().unwrap_or(0)),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Int(0),
            },
            KI::DequeGet => {
                let idx = usize::try_from(arg_int(1)).ok();
                match self.ext_collections.check_deque(arg_int(0)) {
                    Ok(dq) => RuntimeValue::Int(idx.and_then(|i| dq.get(i).copied()).unwrap_or(0)),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => RuntimeValue::Int(0),
                }
            }
            KI::DequeLen => match self.ext_collections.check_deque(arg_int(0)) {
                Ok(dq) => RuntimeValue::Int(dq.len() as i64),
                Err(k) if strict => return Err(map_col_err(k)),
                Err(_) => RuntimeValue::Int(0),
            },
            KI::DequeClear => {
                match self.ext_collections.check_deque_mut(arg_int(0)) {
                    Ok(dq) => dq.clear(),
                    Err(k) if strict => return Err(map_col_err(k)),
                    Err(_) => {}
                }
                RuntimeValue::Void
            }
            KI::DequeFree => {
                if let Err(k) = self.ext_collections.free_deque_checked(arg_int(0))
                    && strict
                {
                    return Err(map_col_err(k));
                }
                RuntimeValue::Void
            }
            _ => unreachable!("filtered by caller"),
        })
    }
}

fn align_up_u32(value: u32, align: u32) -> u32 {
    let a = align.max(1);
    (value + a - 1) & !(a - 1)
}

fn type_size_align_primitive(types: &TypeInterner, ty: TypeId) -> (u32, u32) {
    match types.kind(ty) {
        TypeKind::Primitive(PrimitiveType::Void) => (0, 1),
        TypeKind::Primitive(PrimitiveType::Bool | PrimitiveType::U8 | PrimitiveType::I8) => (1, 1),
        TypeKind::Primitive(PrimitiveType::U16 | PrimitiveType::I16) => (2, 2),
        TypeKind::Primitive(PrimitiveType::Char | PrimitiveType::U32 | PrimitiveType::I32) => {
            (4, 4)
        }
        TypeKind::Slice(_) | TypeKind::Primitive(PrimitiveType::StrSlice) => (16, 8),
        TypeKind::Primitive(PrimitiveType::VectorI64x2) => (16, 16),
        TypeKind::Tuple(elements) => {
            let mut offset = 0u32;
            let mut agg_align = 1u32;
            for &element in types.list(elements) {
                let (sz, al) = type_size_align_primitive(types, element);
                offset = align_up_u32(offset, al);
                offset += sz;
                agg_align = agg_align.max(al);
            }
            (align_up_u32(offset, agg_align), agg_align)
        }
        _ => (8, 8),
    }
}

fn static_type_size_align(program: &MirProgram, types: &TypeInterner, ty: TypeId) -> (u32, u32) {
    if matches!(types.kind(ty), TypeKind::Nominal { .. })
        && let Some((agg_id, agg)) = program.aggregates().find(|(_, a)| a.ty == ty)
    {
        let attrs = program.aggregate_attrs(agg_id);
        match agg.kind {
            crate::MirAggregateKind::Struct => {
                let mut offset = 0u32;
                let mut agg_align = 1u32;
                if let Some(forced) = attrs.align {
                    agg_align = agg_align.max(forced.max(1));
                }
                for &fid in program.aggregate_fields(agg) {
                    if let Some(field) = program.field(fid) {
                        let (sz, nat_al) = type_size_align_primitive(types, field.ty);
                        let al = if attrs.packed { 1 } else { nat_al };
                        offset = align_up_u32(offset, al);
                        offset += sz;
                        if !attrs.packed {
                            agg_align = agg_align.max(al);
                        }
                    }
                }
                let total = align_up_u32(offset, agg_align);
                let out_align = attrs
                    .align
                    .map_or(if attrs.packed { 1 } else { 8 }, |a| a.max(1));
                return (total, out_align);
            }
            crate::MirAggregateKind::Enum => {
                let mut max_total = 8u32;
                for &vid in program.aggregate_variants(agg) {
                    if let Some(var) = program.variant(vid) {
                        let mut offset = 8u32;
                        let mut agg_align = 8u32;
                        for &fid in program.variant_fields(var) {
                            if let Some(field) = program.field(fid) {
                                let (sz, al) = type_size_align_primitive(types, field.ty);
                                offset = align_up_u32(offset, al);
                                offset += sz;
                                agg_align = agg_align.max(al);
                            }
                        }
                        max_total = max_total.max(align_up_u32(offset, agg_align));
                    }
                }
                let out_align = attrs
                    .align
                    .map_or(if attrs.packed { 1 } else { 8 }, |a| a.max(1));
                return (max_total, out_align);
            }
        }
    }
    type_size_align_primitive(types, ty)
}
