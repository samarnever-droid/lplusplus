use std::collections::BTreeMap;

use super::super::InterpreterErrorKind;

const MAX_REGION_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllocKind {
    Heap,
    Stack { frame_depth: usize },
    Static,
}

#[derive(Debug, Clone)]
struct AllocRegion {
    base: u64,
    bytes: Vec<u8>,
    init: Vec<bool>,
    kind: AllocKind,
    alive: bool,
}

#[derive(Debug, Default)]
pub(in crate::interpret) struct VirtualMemory {
    regions: Vec<AllocRegion>,
    static_ids: BTreeMap<i64, usize>,
}

impl VirtualMemory {
    pub(in crate::interpret) fn alloc_heap(
        &mut self,
        size: usize,
        zeroed: bool,
    ) -> Result<i64, InterpreterErrorKind> {
        self.push_region(size, zeroed, AllocKind::Heap)
    }

    pub(in crate::interpret) fn alloc_stack(
        &mut self,
        size: usize,
        frame_depth: usize,
    ) -> Result<i64, InterpreterErrorKind> {
        self.push_region(size, false, AllocKind::Stack { frame_depth })
    }

    pub(in crate::interpret) fn static_zero_buf(
        &mut self,
        id: i64,
        size: usize,
    ) -> Result<i64, InterpreterErrorKind> {
        if let Some(&idx) = self.static_ids.get(&id) {
            let region = &mut self.regions[idx];
            if size > region.bytes.len() && size <= MAX_REGION_BYTES {
                region.bytes.resize(size, 0);
                region.init.resize(size, true);
            }
            return Ok(region.base as i64);
        }
        let addr = self.push_region(size, true, AllocKind::Static)?;
        let idx = self.regions.len() - 1;
        self.static_ids.insert(id, idx);
        Ok(addr)
    }

    fn push_region(
        &mut self,
        size: usize,
        zeroed: bool,
        kind: AllocKind,
    ) -> Result<i64, InterpreterErrorKind> {
        if size > MAX_REGION_BYTES {
            return Err(InterpreterErrorKind::UndefinedBehavior(
                "allocation size exceeds virtual memory limit",
            ));
        }
        let alloc_num = (self.regions.len() as u64) + 1;
        let base = alloc_num << 32;
        if base > i64::MAX as u64 {
            return Err(InterpreterErrorKind::UndefinedBehavior(
                "virtual address space exhausted",
            ));
        }
        self.regions.push(AllocRegion {
            base,
            bytes: vec![0u8; size],
            init: vec![zeroed; size],
            kind,
            alive: true,
        });
        Ok(base as i64)
    }

    pub(in crate::interpret) fn pop_stack_frame(&mut self, frame_depth: usize) {
        for region in &mut self.regions {
            if let AllocKind::Stack { frame_depth: d } = region.kind
                && d >= frame_depth
            {
                region.alive = false;
            }
        }
    }

    fn resolve(&self, addr: u64) -> Result<(usize, usize), InterpreterErrorKind> {
        if addr == 0 {
            return Err(InterpreterErrorKind::NullPointerDereference);
        }
        let alloc_id = (addr >> 32) as usize;
        let offset = (addr & 0xFFFF_FFFF) as usize;
        if alloc_id == 0 || alloc_id > self.regions.len() {
            return Err(InterpreterErrorKind::InvalidPointerProvenance { addr });
        }
        let idx = alloc_id - 1;
        let region = &self.regions[idx];
        if !region.alive {
            return Err(match region.kind {
                AllocKind::Stack { .. } => InterpreterErrorKind::UseAfterReturn,
                AllocKind::Heap | AllocKind::Static => InterpreterErrorKind::UseAfterFree,
            });
        }
        Ok((idx, offset))
    }

    pub(in crate::interpret) fn free_heap(&mut self, ptr: u64) -> Result<(), InterpreterErrorKind> {
        if ptr == 0 {
            return Ok(());
        }
        let alloc_id = (ptr >> 32) as usize;
        let offset = (ptr & 0xFFFF_FFFF) as usize;
        if alloc_id == 0 || alloc_id > self.regions.len() {
            return Err(InterpreterErrorKind::InvalidFree);
        }
        let region = &mut self.regions[alloc_id - 1];
        if !region.alive {
            return Err(match region.kind {
                AllocKind::Stack { .. } => InterpreterErrorKind::UseAfterReturn,
                AllocKind::Heap | AllocKind::Static => InterpreterErrorKind::DoubleFree,
            });
        }
        if region.kind != AllocKind::Heap || offset != 0 {
            return Err(InterpreterErrorKind::InvalidFree);
        }
        region.alive = false;
        Ok(())
    }

    pub(in crate::interpret) fn realloc_heap(
        &mut self,
        ptr: u64,
        new_size: usize,
    ) -> Result<i64, InterpreterErrorKind> {
        if ptr == 0 {
            return self.alloc_heap(new_size, false);
        }
        let (idx, off) = self.resolve(ptr)?;
        if self.regions[idx].kind != AllocKind::Heap || off != 0 {
            return Err(InterpreterErrorKind::InvalidFree);
        }
        if new_size == 0 {
            self.regions[idx].alive = false;
            return Ok(0);
        }
        let new_addr = self.alloc_heap(new_size, false)?;
        let new_idx = self.regions.len() - 1;
        let copy_len = self.regions[idx].bytes.len().min(new_size);
        let (old_bytes, old_init) = (
            self.regions[idx].bytes[..copy_len].to_vec(),
            self.regions[idx].init[..copy_len].to_vec(),
        );
        self.regions[new_idx].bytes[..copy_len].copy_from_slice(&old_bytes);
        self.regions[new_idx].init[..copy_len].copy_from_slice(&old_init);
        self.regions[idx].alive = false;
        Ok(new_addr)
    }

    pub(in crate::interpret) fn offset_ptr(
        &self,
        addr: u64,
        byte_delta: i64,
    ) -> Result<u64, InterpreterErrorKind> {
        if addr == 0 {
            return if byte_delta == 0 {
                Ok(0)
            } else {
                Err(InterpreterErrorKind::NullPointerDereference)
            };
        }
        let (idx, off) = self.resolve(addr)?;
        let region = &self.regions[idx];
        let new_off = (off as i128) + (byte_delta as i128);
        if new_off < 0 || new_off > region.bytes.len() as i128 {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: new_off.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
                size: region.bytes.len(),
                access: 0,
            });
        }
        Ok(region.base + (new_off as u64))
    }

    pub(in crate::interpret) fn read_bytes(
        &self,
        addr: u64,
        len: usize,
        align: usize,
    ) -> Result<&[u8], InterpreterErrorKind> {
        if addr == 0 {
            return Err(InterpreterErrorKind::NullPointerDereference);
        }
        let (idx, off) = self.resolve(addr)?;
        if align > 1 && !off.is_multiple_of(align) {
            return Err(InterpreterErrorKind::UnalignedPointerAccess { addr, align });
        }
        let region = &self.regions[idx];
        let Some(end) = off.checked_add(len) else {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: off as i64,
                size: region.bytes.len(),
                access: len,
            });
        };
        if end > region.bytes.len() {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: off as i64,
                size: region.bytes.len(),
                access: len,
            });
        }
        for i in off..end {
            if !region.init[i] {
                return Err(InterpreterErrorKind::UninitializedMemoryRead { offset: i });
            }
        }
        Ok(&region.bytes[off..end])
    }

    pub(in crate::interpret) fn write_bytes(
        &mut self,
        addr: u64,
        data: &[u8],
        align: usize,
    ) -> Result<(), InterpreterErrorKind> {
        if addr == 0 {
            return Err(InterpreterErrorKind::NullPointerDereference);
        }
        let (idx, off) = self.resolve(addr)?;
        if align > 1 && !off.is_multiple_of(align) {
            return Err(InterpreterErrorKind::UnalignedPointerAccess { addr, align });
        }
        let region = &mut self.regions[idx];
        let len = data.len();
        let Some(end) = off.checked_add(len) else {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: off as i64,
                size: region.bytes.len(),
                access: len,
            });
        };
        if end > region.bytes.len() {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: off as i64,
                size: region.bytes.len(),
                access: len,
            });
        }
        region.bytes[off..end].copy_from_slice(data);
        for slot in &mut region.init[off..end] {
            *slot = true;
        }
        Ok(())
    }

    pub(in crate::interpret) fn read_scalar_le(
        &self,
        addr: u64,
        size: usize,
        align: usize,
        signed: bool,
    ) -> Result<i64, InterpreterErrorKind> {
        let bytes = self.read_bytes(addr, size, align)?;
        Ok(match size {
            1 => {
                if signed {
                    i64::from(bytes[0] as i8)
                } else {
                    i64::from(bytes[0])
                }
            }
            2 => {
                let raw = u16::from_le_bytes([bytes[0], bytes[1]]);
                if signed {
                    i64::from(raw as i16)
                } else {
                    i64::from(raw)
                }
            }
            4 => {
                let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                if signed {
                    i64::from(raw as i32)
                } else {
                    i64::from(raw)
                }
            }
            8 => {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(bytes);
                i64::from_le_bytes(buf)
            }
            _ => {
                return Err(InterpreterErrorKind::UndefinedBehavior(
                    "unsupported scalar read width",
                ));
            }
        })
    }

    pub(in crate::interpret) fn write_scalar_le(
        &mut self,
        addr: u64,
        size: usize,
        align: usize,
        value: i64,
    ) -> Result<(), InterpreterErrorKind> {
        let raw = value.to_le_bytes();
        match size {
            1 | 2 | 4 | 8 => self.write_bytes(addr, &raw[..size], align),
            _ => Err(InterpreterErrorKind::UndefinedBehavior(
                "unsupported scalar write width",
            )),
        }
    }

    pub(in crate::interpret) fn memcpy(
        &mut self,
        dst: u64,
        src: u64,
        len: usize,
        allow_overlap: bool,
    ) -> Result<(), InterpreterErrorKind> {
        if len == 0 {
            if dst != 0 {
                let _ = self.resolve(dst)?;
            }
            if src != 0 {
                let _ = self.resolve(src)?;
            }
            return Ok(());
        }
        let (dst_idx, dst_off) = self.resolve(dst)?;
        let (src_idx, src_off) = self.resolve(src)?;
        let dst_end = dst_off
            .checked_add(len)
            .ok_or(InterpreterErrorKind::PointerOutOfBounds {
                offset: dst_off as i64,
                size: self.regions[dst_idx].bytes.len(),
                access: len,
            })?;
        let src_end = src_off
            .checked_add(len)
            .ok_or(InterpreterErrorKind::PointerOutOfBounds {
                offset: src_off as i64,
                size: self.regions[src_idx].bytes.len(),
                access: len,
            })?;
        if dst_end > self.regions[dst_idx].bytes.len() {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: dst_off as i64,
                size: self.regions[dst_idx].bytes.len(),
                access: len,
            });
        }
        if src_end > self.regions[src_idx].bytes.len() {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: src_off as i64,
                size: self.regions[src_idx].bytes.len(),
                access: len,
            });
        }
        if !allow_overlap && dst_idx == src_idx && dst_off < src_end && src_off < dst_end {
            return Err(InterpreterErrorKind::OverlappingMemoryCopy);
        }
        let tmp_bytes = self.regions[src_idx].bytes[src_off..src_end].to_vec();
        let tmp_init = self.regions[src_idx].init[src_off..src_end].to_vec();
        self.regions[dst_idx].bytes[dst_off..dst_end].copy_from_slice(&tmp_bytes);
        self.regions[dst_idx].init[dst_off..dst_end].copy_from_slice(&tmp_init);
        Ok(())
    }

    pub(in crate::interpret) fn memset(
        &mut self,
        dst: u64,
        byte: u8,
        len: usize,
    ) -> Result<(), InterpreterErrorKind> {
        if len == 0 {
            if dst != 0 {
                let _ = self.resolve(dst)?;
            }
            return Ok(());
        }
        let (idx, off) = self.resolve(dst)?;
        let region = &mut self.regions[idx];
        let end = off
            .checked_add(len)
            .ok_or(InterpreterErrorKind::PointerOutOfBounds {
                offset: off as i64,
                size: region.bytes.len(),
                access: len,
            })?;
        if end > region.bytes.len() {
            return Err(InterpreterErrorKind::PointerOutOfBounds {
                offset: off as i64,
                size: region.bytes.len(),
                access: len,
            });
        }
        for slot in &mut region.bytes[off..end] {
            *slot = byte;
        }
        for slot in &mut region.init[off..end] {
            *slot = true;
        }
        Ok(())
    }

    pub(in crate::interpret) fn memcmp(
        &self,
        a: u64,
        b: u64,
        len: usize,
    ) -> Result<i32, InterpreterErrorKind> {
        if len == 0 {
            return Ok(0);
        }
        let lhs = self.read_bytes(a, len, 1)?;
        let rhs = self.read_bytes(b, len, 1)?;
        for (l, r) in lhs.iter().zip(rhs.iter()) {
            if l != r {
                return Ok(i32::from(*l) - i32::from(*r));
            }
        }
        Ok(0)
    }

    pub(in crate::interpret) fn strlen(&self, ptr: u64) -> Result<usize, InterpreterErrorKind> {
        let (idx, start) = self.resolve(ptr)?;
        let region = &self.regions[idx];
        let mut cur = start;
        loop {
            if cur >= region.bytes.len() {
                return Err(InterpreterErrorKind::PointerOutOfBounds {
                    offset: cur as i64,
                    size: region.bytes.len(),
                    access: 1,
                });
            }
            if !region.init[cur] {
                return Err(InterpreterErrorKind::UninitializedMemoryRead { offset: cur });
            }
            if region.bytes[cur] == 0 {
                return Ok(cur - start);
            }
            cur += 1;
        }
    }

    pub(in crate::interpret) fn check_leaks(&self) -> Result<(), InterpreterErrorKind> {
        let mut allocations = 0usize;
        let mut bytes = 0usize;
        for region in &self.regions {
            if region.alive && region.kind == AllocKind::Heap {
                allocations += 1;
                bytes += region.bytes.len();
            }
        }
        if allocations > 0 {
            return Err(InterpreterErrorKind::RawMemoryLeak { allocations, bytes });
        }
        Ok(())
    }
}
