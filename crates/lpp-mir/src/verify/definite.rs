use std::collections::VecDeque;

use lpp_hir::ArenaId;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefiniteInitializationLimits {
    pub max_state_words: usize,
    pub max_iterations: usize,
}

impl Default for DefiniteInitializationLimits {
    fn default() -> Self {
        Self {
            max_state_words: 1_024_000_000,
            max_iterations: 8_000_000,
        }
    }
}

pub(super) fn verify_definite_initialization(
    program: &MirProgram,
    limits: DefiniteInitializationLimits,
) -> Vec<MirVerificationError> {
    let mut errors = Vec::new();
    let mut local_positions = vec![usize::MAX; program.local_count()];
    let mut block_positions = vec![usize::MAX; program.block_count()];
    for (function_id, function) in program.functions() {
        analyze_function(
            program,
            function_id,
            function,
            limits,
            &mut local_positions,
            &mut block_positions,
            &mut errors,
        );
    }
    errors
}

fn analyze_function(
    program: &MirProgram,
    function_id: MirFunctionId,
    function: &crate::MirFunction,
    limits: DefiniteInitializationLimits,
    local_positions: &mut [usize],
    block_positions: &mut [usize],
    errors: &mut Vec<MirVerificationError>,
) {
    let locals = program.function_locals(function);
    let blocks = program.function_blocks(function);

    for (position, local) in locals.iter().enumerate() {
        local_positions[local.index()] = position;
    }
    let mut entry_state = DenseBitSet::empty(locals.len());
    for parameter in program.function_parameters(function) {
        entry_state.insert(local_positions[parameter.index()]);
    }
    // A terminal entry needs no fixed point. Keep the normal
    // zero-iteration diagnostic and the state budget above.
    if blocks.len() == 1
        && limits.max_iterations > 0
        && matches!(
            program.block(function.entry).unwrap().terminator,
            Terminator::Return(_) | Terminator::Unreachable
        )
    {
        let word_count = locals.len().div_ceil(64);
        let required_words = word_count
            .checked_mul(blocks.len())
            .and_then(|words| words.checked_mul(2));
        if required_words.is_none_or(|required| required > limits.max_state_words) {
            errors.push(MirVerificationError {
                function: Some(function_id),
                block: None,
                instruction: None,
                origin: function.origin,
                kind: MirVerificationErrorKind::DefiniteInitializationLimit {
                    resource: DefiniteInitializationResource::StateWords,
                    required: required_words.unwrap_or(usize::MAX),
                    limit: limits.max_state_words,
                },
            });
            for local in locals {
                local_positions[local.index()] = usize::MAX;
            }
            return;
        }
        check_block_reads(
            program,
            function_id,
            function.entry,
            &mut entry_state,
            local_positions,
            errors,
        );
        for local in locals {
            local_positions[local.index()] = usize::MAX;
        }
        return;
    }
    for (position, block) in blocks.iter().enumerate() {
        block_positions[block.index()] = position;
    }
    let entry = block_positions[function.entry.index()];
    let mut successors = vec![Vec::new(); blocks.len()];
    let mut predecessors = vec![Vec::new(); blocks.len()];
    for (position, block_id) in blocks.iter().enumerate() {
        let block = program
            .block(*block_id)
            .expect("structural verification precedes definite initialization");
        for successor in terminator_successors(program, block.terminator) {
            let target = block_positions[successor.index()];
            successors[position].push(target);
            predecessors[target].push(position);
        }
    }

    let mut reachable = vec![false; blocks.len()];
    let mut queue = VecDeque::from([entry]);
    reachable[entry] = true;
    while let Some(block) = queue.pop_front() {
        for successor in &successors[block] {
            if !reachable[*successor] {
                reachable[*successor] = true;
                queue.push_back(*successor);
            }
        }
    }

    // Compute locals definitely initialized by the end of `entry` (parameters +
    // entry-block assignments). Because `entry` dominates all reachable blocks,
    // these locals are always initialized on entry to every non-entry block.
    let mut entry_out = entry_state.clone();
    {
        let entry_block = program.block(blocks[entry]).unwrap();
        for &id in program.block_instructions(entry_block) {
            if let InstructionKind::Assign { target, .. } = program.instruction(id).unwrap().kind {
                entry_out.insert(local_positions[target.index()]);
            }
        }
    }

    // Identify locals that actually cross basic-block boundaries (referenced in
    // more than one reachable block and not already initialized by `entry`).
    // Block-local temporaries never flow across CFG edges and are checked
    // directly within their single owning block, avoiding O(blocks * locals)
    // bitset blowup on large generated functions.
    const UNSEEN: usize = usize::MAX;
    const MULTI_BLOCK: usize = usize::MAX - 1;
    let mut owner_block = vec![UNSEEN; locals.len()];
    for (position, block_id) in blocks.iter().enumerate() {
        if !reachable[position] {
            continue;
        }
        let block = program.block(*block_id).unwrap();
        let mut mark = |local: MirLocalId| {
            let lp = local_positions[local.index()];
            if lp < locals.len() && !entry_out.contains(lp) {
                let slot = &mut owner_block[lp];
                if *slot == UNSEEN {
                    *slot = position;
                } else if *slot != position {
                    *slot = MULTI_BLOCK;
                }
            }
        };
        for &id in program.block_instructions(block) {
            let inst = program.instruction(id).unwrap();
            for op in instruction_operands(program, inst.kind) {
                if let Operand::Copy(local) = op {
                    mark(local);
                }
            }
            if let InstructionKind::Assign { target, .. } = inst.kind {
                mark(target);
            }
        }
        for op in terminator_operands(block.terminator) {
            if let Operand::Copy(local) = op {
                mark(local);
            }
        }
    }

    let mut full_to_tracked = vec![usize::MAX; locals.len()];
    let mut tracked_to_full = Vec::new();
    for (lp, &owner) in owner_block.iter().enumerate() {
        if owner == MULTI_BLOCK {
            full_to_tracked[lp] = tracked_to_full.len();
            tracked_to_full.push(lp);
        }
    }
    let tracked_count = tracked_to_full.len();
    let word_count = tracked_count.max(1).div_ceil(64);
    let required_words = word_count
        .checked_mul(blocks.len())
        .and_then(|words| words.checked_mul(2));
    if required_words.is_none_or(|required| required > limits.max_state_words) {
        errors.push(MirVerificationError {
            function: Some(function_id),
            block: None,
            instruction: None,
            origin: function.origin,
            kind: MirVerificationErrorKind::DefiniteInitializationLimit {
                resource: DefiniteInitializationResource::StateWords,
                required: required_words.unwrap_or(usize::MAX),
                limit: limits.max_state_words,
            },
        });
        for local in locals {
            local_positions[local.index()] = usize::MAX;
        }
        for block in blocks {
            block_positions[block.index()] = usize::MAX;
        }
        return;
    }

    let tracked_entry_state = DenseBitSet::empty(tracked_count);
    let mut outputs = vec![DenseBitSet::full(tracked_count); blocks.len()];
    let read_input = |position: usize, outputs: &[DenseBitSet], state: &mut DenseBitSet| {
        if position == entry {
            state.copy_from(&tracked_entry_state);
            return;
        }
        let mut preds = predecessors[position]
            .iter()
            .copied()
            .filter(|&p| reachable[p]);
        let first = preds
            .next()
            .expect("reachable non-entry block has a predecessor");
        state.copy_from(&outputs[first]);
        for pred in preds {
            state.intersect_with(&outputs[pred]);
        }
    };

    // Worklist-based fixpoint over reachable blocks (O(E * tracked_words)).
    let mut worklist = VecDeque::with_capacity(blocks.len());
    let mut in_worklist = vec![false; blocks.len()];
    let mut reachable_count = 0usize;
    for position in 0..blocks.len() {
        if reachable[position] {
            worklist.push_back(position);
            in_worklist[position] = true;
            reachable_count += 1;
        }
    }
    let max_pops = limits.max_iterations.saturating_mul(reachable_count.max(1));
    let mut pops = 0usize;
    let mut initialized_tracked = DenseBitSet::empty(tracked_count);

    while let Some(position) = worklist.pop_front() {
        if pops >= max_pops {
            errors.push(MirVerificationError {
                function: Some(function_id),
                block: None,
                instruction: None,
                origin: function.origin,
                kind: MirVerificationErrorKind::DefiniteInitializationLimit {
                    resource: DefiniteInitializationResource::Iterations,
                    required: limits.max_iterations.saturating_add(1),
                    limit: limits.max_iterations,
                },
            });
            for local in locals {
                local_positions[local.index()] = usize::MAX;
            }
            for block in blocks {
                block_positions[block.index()] = usize::MAX;
            }
            return;
        }
        pops += 1;
        in_worklist[position] = false;

        read_input(position, &outputs, &mut initialized_tracked);
        let block = program.block(blocks[position]).unwrap();
        for &id in program.block_instructions(block) {
            if let InstructionKind::Assign { target, .. } = program.instruction(id).unwrap().kind {
                let lp = local_positions[target.index()];
                let tp = full_to_tracked[lp];
                if tp != usize::MAX {
                    initialized_tracked.insert(tp);
                }
            }
        }
        if outputs[position] != initialized_tracked {
            std::mem::swap(&mut outputs[position], &mut initialized_tracked);
            for &succ in &successors[position] {
                if reachable[succ] && !in_worklist[succ] {
                    in_worklist[succ] = true;
                    worklist.push_back(succ);
                }
            }
        }
    }

    let mut initialized_full = DenseBitSet::empty(locals.len());
    for (position, block_id) in blocks.iter().enumerate() {
        if !reachable[position] {
            continue;
        }
        if position == entry {
            initialized_full.copy_from(&entry_state);
        } else {
            initialized_full.copy_from(&entry_out);
            read_input(position, &outputs, &mut initialized_tracked);
            for (tp, &lp) in tracked_to_full.iter().enumerate() {
                if initialized_tracked.contains(tp) {
                    initialized_full.insert(lp);
                }
            }
        }
        check_block_reads(
            program,
            function_id,
            *block_id,
            &mut initialized_full,
            local_positions,
            errors,
        );
    }

    for local in locals {
        local_positions[local.index()] = usize::MAX;
    }
    for block in blocks {
        block_positions[block.index()] = usize::MAX;
    }
}

fn check_block_reads(
    program: &MirProgram,
    function_id: MirFunctionId,
    block_id: BasicBlockId,
    initialized: &mut DenseBitSet,
    local_positions: &[usize],
    errors: &mut Vec<MirVerificationError>,
) {
    let block = program.block(block_id).unwrap();
    for instruction_id in program.block_instructions(block) {
        let instruction = program.instruction(*instruction_id).unwrap();
        report_uninitialized_reads(
            ReadSite {
                function: function_id,
                block: block_id,
                instruction: Some(*instruction_id),
                origin: instruction.origin,
            },
            instruction_operands(program, instruction.kind),
            initialized,
            local_positions,
            errors,
        );
        if let InstructionKind::Assign { target, .. } = instruction.kind {
            initialized.insert(local_positions[target.index()]);
        }
    }
    report_uninitialized_reads(
        ReadSite {
            function: function_id,
            block: block_id,
            instruction: None,
            origin: block.origin,
        },
        terminator_operands(block.terminator),
        initialized,
        local_positions,
        errors,
    );
}

#[derive(Clone, Copy)]
struct ReadSite {
    function: MirFunctionId,
    block: BasicBlockId,
    instruction: Option<InstructionId>,
    origin: OriginId,
}

fn report_uninitialized_reads(
    site: ReadSite,
    operands: impl IntoIterator<Item = Operand>,
    initialized: &DenseBitSet,
    positions: &[usize],
    errors: &mut Vec<MirVerificationError>,
) {
    for operand in operands {
        if let Operand::Copy(local) = operand
            && !initialized.contains(positions[local.index()])
        {
            errors.push(MirVerificationError {
                function: Some(site.function),
                block: Some(site.block),
                instruction: site.instruction,
                origin: site.origin,
                kind: MirVerificationErrorKind::UninitializedRead(local),
            });
        }
    }
}

/// All reads in a verified MIR instruction, including place roots and indices.
pub fn instruction_operands(program: &MirProgram, instruction: InstructionKind) -> Vec<Operand> {
    match instruction {
        InstructionKind::Assign { value, .. } => rvalue_operands(program, value),
        InstructionKind::Store { place, value } => {
            let mut operands = place_operands(program, place);
            operands.push(value);
            operands
        }
    }
}

fn rvalue_operands(program: &MirProgram, value: Rvalue) -> Vec<Operand> {
    match value {
        Rvalue::Use(operand) | Rvalue::Unary { operand, .. } | Rvalue::ListLen(operand) => {
            vec![operand]
        }
        Rvalue::Binary { left, right, .. } => vec![left, right],
        Rvalue::Tuple(operands)
        | Rvalue::List(operands)
        | Rvalue::ConstructStruct {
            fields: operands, ..
        }
        | Rvalue::ConstructVariant {
            fields: operands, ..
        } => program.operands(operands).to_vec(),
        Rvalue::Load(place) => place_operands(program, place),
        Rvalue::Call { callee, arguments } => {
            let mut operands = Vec::with_capacity(arguments.len().saturating_add(1));
            operands.push(callee);
            operands.extend_from_slice(program.operands(arguments));
            operands
        }
        Rvalue::ExternalCall { arguments, .. } => program.operands(arguments).to_vec(),
        Rvalue::Builtin {
            builtin: _,
            arguments,
        } => program.operands(arguments).to_vec(),
        Rvalue::MakeClosure {
            function: _,
            captures,
        } => program.operands(captures).to_vec(),
        Rvalue::Cast { value: operand, .. } | Rvalue::Await(operand) | Rvalue::Spawn(operand) => {
            vec![operand]
        }
        Rvalue::Intrinsic { arguments, .. } => program.operands(arguments).to_vec(),
    }
}

fn place_operands(program: &MirProgram, place: MirPlaceId) -> Vec<Operand> {
    let place = program
        .place(place)
        .expect("structural verification precedes definite initialization");
    let mut operands = vec![Operand::Copy(place.root)];
    operands.extend(program.place_projections(place).iter().filter_map(
        |projection| match projection {
            PlaceProjection::ListIndex(index) => Some(*index),
            PlaceProjection::Downcast(_)
            | PlaceProjection::Field(_)
            | PlaceProjection::TupleField(_) => None,
        },
    ));
    operands
}

/// Operands read by a block terminator.
pub fn terminator_operands(terminator: Terminator) -> Vec<Operand> {
    match terminator {
        Terminator::Branch { condition, .. } => vec![condition],
        Terminator::SwitchEnum { subject, .. } => vec![subject],
        Terminator::Return(Some(value)) => vec![value],
        Terminator::Goto(_) | Terminator::Return(None) | Terminator::Unreachable => Vec::new(),
    }
}

fn terminator_successors(program: &MirProgram, terminator: Terminator) -> Vec<BasicBlockId> {
    match terminator {
        Terminator::Goto(target) => vec![target],
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => vec![then_block, else_block],
        Terminator::SwitchEnum { targets, .. } => program.switch_targets(targets).to_vec(),
        Terminator::Return(_) | Terminator::Unreachable => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DenseBitSet {
    words: Vec<u64>,
}

impl DenseBitSet {
    fn empty(bits: usize) -> Self {
        Self {
            words: vec![0; bits.div_ceil(64)],
        }
    }

    fn full(bits: usize) -> Self {
        let mut set = Self {
            words: vec![u64::MAX; bits.div_ceil(64)],
        };
        if let Some(last) = set.words.last_mut()
            && !bits.is_multiple_of(64)
        {
            *last = (1_u64 << (bits % 64)) - 1;
        }
        set
    }

    fn insert(&mut self, bit: usize) {
        self.words[bit / 64] |= 1_u64 << (bit % 64);
    }

    fn contains(&self, bit: usize) -> bool {
        self.words[bit / 64] & (1_u64 << (bit % 64)) != 0
    }

    fn copy_from(&mut self, other: &Self) {
        self.words.copy_from_slice(&other.words);
    }

    fn intersect_with(&mut self, other: &Self) {
        for (word, other) in self.words.iter_mut().zip(&other.words) {
            *word &= *other;
        }
    }
}
