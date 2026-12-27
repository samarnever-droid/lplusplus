//! Pure-Rust freestanding bare-metal ELF support objects (`x86_64-unknown-none`,
//! `aarch64-unknown-none`).
//!
//! Produces deterministic relocatable ELF64 objects containing the hardware
//! instruction sequences for `lpp_arch_*` kernel intrinsics, `lpp_panic_div_zero`,
//! and an optional Multiboot2 header block — requiring zero external C compiler
//! or assembler on any host platform.

use object::write::{Object, Relocation, SectionId, Symbol, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, RelocationFlags, SectionKind, SymbolFlags, SymbolKind,
    SymbolScope, elf,
};

use crate::Machine;

fn add_code_symbol(obj: &mut Object<'_>, section: SectionId, name: &str, bytes: &[u8]) {
    add_code_symbol_scoped(obj, section, name, bytes, false);
}

fn add_code_symbol_scoped(
    obj: &mut Object<'_>,
    section: SectionId,
    name: &str,
    bytes: &[u8],
    weak: bool,
) {
    let offset = obj.append_section_data(section, bytes, 16);
    obj.add_symbol(Symbol {
        name: name.as_bytes().to_vec(),
        value: offset,
        size: bytes.len() as u64,
        kind: SymbolKind::Text,
        scope: SymbolScope::Dynamic,
        weak,
        section: SymbolSection::Section(section),
        flags: SymbolFlags::None,
    });
}

fn push_a64(buf: &mut Vec<u8>, insns: &[u32]) {
    for insn in insns {
        buf.extend_from_slice(&insn.to_le_bytes());
    }
}

/// Emit a deterministic ELF64 relocatable object containing the bare-metal
/// `lpp_arch_*` hardware instruction wrappers and `lpp_panic_div_zero` halt loop
/// for `machine`.
#[must_use]
pub fn freestanding_arch_object(machine: Machine) -> Vec<u8> {
    let arch = match machine {
        Machine::X86_64 => Architecture::X86_64,
        Machine::Aarch64 => Architecture::Aarch64,
    };
    let mut obj = Object::new(BinaryFormat::Elf, arch, Endianness::Little);
    let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::Text);

    match machine {
        Machine::X86_64 => {
            // Port I/O (System V AMD64: port in rdi/di, val in rsi/esi)
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_port_in8",
                &[0x66, 0x89, 0xfa, 0x31, 0xc0, 0xec, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_port_in16",
                &[0x66, 0x89, 0xfa, 0x31, 0xc0, 0x66, 0xed, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_port_in32",
                &[0x66, 0x89, 0xfa, 0xed, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_port_out8",
                &[0x66, 0x89, 0xfa, 0x89, 0xf0, 0xee, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_port_out16",
                &[0x66, 0x89, 0xfa, 0x89, 0xf0, 0x66, 0xef, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_port_out32",
                &[0x66, 0x89, 0xfa, 0x89, 0xf0, 0xef, 0xc3],
            );

            // Interrupts & halt/pause
            add_code_symbol(&mut obj, text, "lpp_arch_cpu_cli", &[0xfa, 0xc3]);
            add_code_symbol(&mut obj, text, "lpp_arch_cpu_sti", &[0xfb, 0xc3]);
            add_code_symbol(&mut obj, text, "lpp_arch_cpu_hlt", &[0xf4, 0xc3]);
            add_code_symbol(&mut obj, text, "lpp_cpu_pause", &[0xf3, 0x90, 0xc3]);

            // TSC, Control Registers, MSRs, Descriptor Tables, TLB
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_rdtsc",
                &[0x0f, 0x31, 0x48, 0xc1, 0xe2, 0x20, 0x48, 0x09, 0xd0, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_read_cr0",
                &[0x0f, 0x20, 0xc0, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_read_cr2",
                &[0x0f, 0x20, 0xd0, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_read_cr3",
                &[0x0f, 0x20, 0xd8, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_read_cr4",
                &[0x0f, 0x20, 0xe0, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_write_cr3",
                &[0x0f, 0x22, 0xdf, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_write_cr4",
                &[0x0f, 0x22, 0xe7, 0xc3],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_rdmsr",
                &[
                    0x89, 0xf9, 0x0f, 0x32, 0x48, 0xc1, 0xe2, 0x20, 0x48, 0x09, 0xd0, 0xc3,
                ],
            );
            add_code_symbol(
                &mut obj,
                text,
                "lpp_arch_wrmsr",
                &[
                    0x89, 0xf9, 0x89, 0xf0, 0x48, 0x89, 0xf2, 0x48, 0xc1, 0xea, 0x20, 0x0f, 0x30,
                    0xc3,
                ],
            );
            add_code_symbol(&mut obj, text, "lpp_arch_lgdt", &[0x0f, 0x01, 0x17, 0xc3]);
            add_code_symbol(&mut obj, text, "lpp_arch_lidt", &[0x0f, 0x01, 0x1f, 0xc3]);
            add_code_symbol(&mut obj, text, "lpp_arch_invlpg", &[0x0f, 0x01, 0x3f, 0xc3]);

            // Freestanding trap on division by zero: cli; hlt; jmp -3 (halt forever)
            add_code_symbol(
                &mut obj,
                text,
                "lpp_panic_div_zero",
                &[0xfa, 0xf4, 0xeb, 0xfd],
            );

            // Weak freestanding memory primitives for LLVM -O2/-O3 loop-idiom
            // lowering (`memset`, `memcpy`, `memmove`, `memcmp`). Marked weak so
            // any strong kernel-provided implementation takes precedence.
            //
            // memset(rdi=dst, esi=val, rdx=n) -> rax=dst
            add_code_symbol_scoped(
                &mut obj,
                text,
                "memset",
                &[
                    0x48, 0x89, 0xf8, // mov rax, rdi
                    0x48, 0x85, 0xd2, // test rdx, rdx
                    0x74, 0x0c, // jz .done
                    0x48, 0x89, 0xd1, // mov rcx, rdx
                    0x40, 0x0f, 0xb6, 0xc6, // movzx eax, sil
                    0x57, // push rdi
                    0xfc, // cld
                    0xf3, 0xaa, // rep stosb
                    0x58, // pop rax
                    0xc3, // ret
                ],
                true,
            );
            // memcpy(rdi=dst, rsi=src, rdx=n) -> rax=dst
            add_code_symbol_scoped(
                &mut obj,
                text,
                "memcpy",
                &[
                    0x48, 0x89, 0xf8, // mov rax, rdi
                    0x48, 0x89, 0xd1, // mov rcx, rdx
                    0xfc, // cld
                    0xf3, 0xa4, // rep movsb
                    0xc3, // ret
                ],
                true,
            );
            // memmove(rdi=dst, rsi=src, rdx=n) -> rax=dst
            add_code_symbol_scoped(
                &mut obj,
                text,
                "memmove",
                &[
                    0x48, 0x89, 0xf8, // mov rax, rdi
                    0x48, 0x89, 0xd1, // mov rcx, rdx
                    0x48, 0x85, 0xc9, // test rcx, rcx
                    0x74, 0x17, // jz .done
                    0x48, 0x39, 0xf7, // cmp rdi, rsi
                    0x76, 0x0f, // jbe .fwd
                    0x48, 0x8d, 0x7c, 0x0f, 0xff, // lea rdi, [rdi + rcx - 1]
                    0x48, 0x8d, 0x74, 0x0e, 0xff, // lea rsi, [rsi + rcx - 1]
                    0xfd, // std
                    0xf3, 0xa4, // rep movsb
                    0xfc, // cld
                    0xc3, // ret
                    // .fwd:
                    0xfc, // cld
                    0xf3, 0xa4, // rep movsb
                    // .done:
                    0xc3, // ret
                ],
                true,
            );
            // memcmp(rdi=a, rsi=b, rdx=n) -> eax
            add_code_symbol_scoped(
                &mut obj,
                text,
                "memcmp",
                &[
                    0x48, 0x85, 0xd2, // test rdx, rdx
                    0x74, 0x13, // jz .eq
                    0x48, 0x89, 0xd1, // mov rcx, rdx
                    0xfc, // cld
                    0xf3, 0xa6, // repe cmpsb
                    0x74, 0x0b, // je .eq
                    0x0f, 0xb6, 0x47, 0xff, // movzx eax, byte [rdi - 1]
                    0x0f, 0xb6, 0x4e, 0xff, // movzx ecx, byte [rsi - 1]
                    0x29, 0xc8, // sub eax, ecx
                    0xc3, // ret
                    // .eq:
                    0x31, 0xc0, // xor eax, eax
                    0xc3, // ret
                ],
                true,
            );
        }
        Machine::Aarch64 => {
            let ret = 0xd65f_03c0_u32;
            let zero_ret = {
                let mut v = Vec::new();
                push_a64(&mut v, &[0xd280_0000, ret]);
                v
            };
            let just_ret = {
                let mut v = Vec::new();
                push_a64(&mut v, &[ret]);
                v
            };
            for sym in [
                "lpp_arch_port_in8",
                "lpp_arch_port_in16",
                "lpp_arch_port_in32",
                "lpp_arch_read_cr0",
                "lpp_arch_read_cr2",
                "lpp_arch_read_cr3",
                "lpp_arch_read_cr4",
                "lpp_arch_rdmsr",
            ] {
                add_code_symbol(&mut obj, text, sym, &zero_ret);
            }
            for sym in [
                "lpp_arch_port_out8",
                "lpp_arch_port_out16",
                "lpp_arch_port_out32",
                "lpp_arch_write_cr3",
                "lpp_arch_write_cr4",
                "lpp_arch_wrmsr",
                "lpp_arch_lgdt",
                "lpp_arch_lidt",
            ] {
                add_code_symbol(&mut obj, text, sym, &just_ret);
            }

            let mut buf = Vec::new();
            push_a64(&mut buf, &[0xd503_42df, ret]); // msr daifset, #2; ret
            add_code_symbol(&mut obj, text, "lpp_arch_cpu_cli", &buf);

            buf.clear();
            push_a64(&mut buf, &[0xd503_42ff, ret]); // msr daifclr, #2; ret
            add_code_symbol(&mut obj, text, "lpp_arch_cpu_sti", &buf);

            buf.clear();
            push_a64(&mut buf, &[0xd503_207f, ret]); // wfi; ret
            add_code_symbol(&mut obj, text, "lpp_arch_cpu_hlt", &buf);

            buf.clear();
            push_a64(&mut buf, &[0xd503_203f, ret]); // yield; ret
            add_code_symbol(&mut obj, text, "lpp_cpu_pause", &buf);

            buf.clear();
            push_a64(&mut buf, &[0xd53b_e040, ret]); // mrs x0, cntvct_el0; ret
            add_code_symbol(&mut obj, text, "lpp_arch_rdtsc", &buf);

            buf.clear();
            push_a64(&mut buf, &[0xd508_871f, 0xd503_3f9f, 0xd503_3fdf, ret]); // tlbi vmalle1; dsb sy; isb; ret
            add_code_symbol(&mut obj, text, "lpp_arch_invlpg", &buf);

            buf.clear();
            push_a64(&mut buf, &[0xd503_207f, 0x17ff_ffff]); // wfi; b -4
            add_code_symbol(&mut obj, text, "lpp_panic_div_zero", &buf);
        }
    }

    obj.write()
        .expect("ELF arch object serialization must succeed")
}

/// Emit a deterministic relocatable ELF64 object containing a 24-byte Multiboot2
/// header in `.multiboot2` so GRUB2 / QEMU can boot the linked kernel ELF.
///
/// On `x86_64`, GRUB2 enters a Multiboot2 (`architecture = 0`) kernel in 32-bit
/// protected mode with paging disabled, no guaranteed stack, and no 64-bit GDT.
/// This object therefore also provides `__lpp_mb2_entry` in `.boot`, which:
/// 1. sets up a 64 KiB 16-byte-aligned boot stack in `.bss`,
/// 2. preserves the Multiboot2 magic (`EAX`) and boot-info pointer (`EBX`) into
///    64-bit `RDI` and `RSI`,
/// 3. zeroes and populates identity-mapped 4-level page tables covering 0..4 GiB
///    using 2 MiB huge pages,
/// 4. enables FPU/SSE (`CR0.EM=0, CR0.MP=1, CR4.OSFXSR|OSXMMEXCPT`), PAE,
///    `IA32_EFER.LME`, and paging (`CR0.PG`),
/// 5. loads a minimal 64-bit GDT and far-jumps into 64-bit long mode,
/// 6. calls `_start(magic, info_ptr)` with a System V AMD64 aligned stack and
///    halts forever if it returns.
#[must_use]
pub fn multiboot2_header_object(machine: Machine) -> Vec<u8> {
    let arch = match machine {
        Machine::X86_64 => Architecture::X86_64,
        Machine::Aarch64 => Architecture::Aarch64,
    };
    let mut obj = Object::new(BinaryFormat::Elf, arch, Endianness::Little);
    let sec = obj.add_section(Vec::new(), b".multiboot2".to_vec(), SectionKind::Text);
    const MAGIC: u32 = 0xE852_50D6;
    const ARCH_I386: u32 = 0;
    const HEADER_LEN: u32 = 24;
    let checksum: u32 = 0u32.wrapping_sub(MAGIC.wrapping_add(ARCH_I386).wrapping_add(HEADER_LEN));
    let mut hdr = Vec::with_capacity(24);
    hdr.extend_from_slice(&MAGIC.to_le_bytes());
    hdr.extend_from_slice(&ARCH_I386.to_le_bytes());
    hdr.extend_from_slice(&HEADER_LEN.to_le_bytes());
    hdr.extend_from_slice(&checksum.to_le_bytes());
    // End tag: type=0 (u16), flags=0 (u16), size=8 (u32)
    hdr.extend_from_slice(&0u16.to_le_bytes());
    hdr.extend_from_slice(&0u16.to_le_bytes());
    hdr.extend_from_slice(&8u32.to_le_bytes());
    let offset = obj.append_section_data(sec, &hdr, 8);
    obj.add_symbol(Symbol {
        name: b"__lpp_multiboot2_header".to_vec(),
        value: offset,
        size: hdr.len() as u64,
        kind: SymbolKind::Text,
        scope: SymbolScope::Dynamic,
        weak: false,
        section: SymbolSection::Section(sec),
        flags: SymbolFlags::None,
    });

    if machine == Machine::X86_64 {
        emit_x86_64_multiboot2_trampoline(&mut obj);
    }

    obj.write()
        .expect("Multiboot2 object serialization must succeed")
}

fn emit_x86_64_multiboot2_trampoline(obj: &mut Object<'_>) {
    let boot = obj.add_section(Vec::new(), b".boot".to_vec(), SectionKind::Text);
    let data = obj.add_section(Vec::new(), b".data.boot".to_vec(), SectionKind::Data);
    let bss = obj.add_section(
        Vec::new(),
        b".bss.boot".to_vec(),
        SectionKind::UninitializedData,
    );

    const BOOT_STACK_SIZE: u64 = 64 * 1024;
    const PAGE_SIZE: u64 = 4096;
    // 1 PML4 + 1 PDPT + 4 PDs (4 GiB identity map via 2 MiB huge pages)
    const PML4_OFF: u64 = 0;
    const PDPT_OFF: u64 = PAGE_SIZE;
    const PD_OFF: u64 = 2 * PAGE_SIZE;
    const PT_BYTES: u64 = 6 * PAGE_SIZE;
    const STACK_OFF: u64 = PT_BYTES;
    const BSS_TOTAL: u64 = STACK_OFF + BOOT_STACK_SIZE;

    obj.append_section_bss(bss, BSS_TOTAL, PAGE_SIZE);
    let bss_sym = |obj: &mut Object<'_>, name: &[u8], off: u64, size: u64| {
        obj.add_symbol(Symbol {
            name: name.to_vec(),
            value: off,
            size,
            kind: SymbolKind::Data,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(bss),
            flags: SymbolFlags::None,
        })
    };
    let pml4_sym = bss_sym(obj, b"__lpp_mb2_pml4", PML4_OFF, PAGE_SIZE);
    let pdpt_sym = bss_sym(obj, b"__lpp_mb2_pdpt", PDPT_OFF, PAGE_SIZE);
    let pd_sym = bss_sym(obj, b"__lpp_mb2_pd", PD_OFF, 4 * PAGE_SIZE);
    let stack_sym = bss_sym(obj, b"__lpp_mb2_stack", STACK_OFF, BOOT_STACK_SIZE);

    // Minimal 64-bit GDT: null, 0x08 (64-bit kernel code), 0x10 (kernel data)
    let mut gdt_bytes = Vec::with_capacity(24);
    gdt_bytes.extend_from_slice(&0x0000_0000_0000_0000_u64.to_le_bytes());
    gdt_bytes.extend_from_slice(&0x00AF_9A00_0000_FFFF_u64.to_le_bytes());
    gdt_bytes.extend_from_slice(&0x00CF_9200_0000_FFFF_u64.to_le_bytes());
    let gdt_off = obj.append_section_data(data, &gdt_bytes, 8);
    let gdt_sym = obj.add_symbol(Symbol {
        name: b"__lpp_mb2_gdt".to_vec(),
        value: gdt_off,
        size: gdt_bytes.len() as u64,
        kind: SymbolKind::Data,
        scope: SymbolScope::Compilation,
        weak: false,
        section: SymbolSection::Section(data),
        flags: SymbolFlags::None,
    });

    // 10-byte GDTR: u16 limit (23), u64 base (&__lpp_mb2_gdt)
    let mut gdtr_bytes = Vec::with_capacity(10);
    gdtr_bytes.extend_from_slice(&23u16.to_le_bytes());
    gdtr_bytes.extend_from_slice(&0u64.to_le_bytes());
    let gdtr_off = obj.append_section_data(data, &gdtr_bytes, 2);
    let gdtr_sym = obj.add_symbol(Symbol {
        name: b"__lpp_mb2_gdtr".to_vec(),
        value: gdtr_off,
        size: gdtr_bytes.len() as u64,
        kind: SymbolKind::Data,
        scope: SymbolScope::Compilation,
        weak: false,
        section: SymbolSection::Section(data),
        flags: SymbolFlags::None,
    });
    obj.add_relocation(
        data,
        Relocation {
            offset: gdtr_off + 2,
            symbol: gdt_sym,
            addend: 0,
            flags: RelocationFlags::Elf {
                r_type: elf::R_X86_64_64,
            },
        },
    )
    .expect("GDTR relocation must succeed");

    let start_sym = obj.add_symbol(Symbol {
        name: b"_start".to_vec(),
        value: 0,
        size: 0,
        kind: SymbolKind::Text,
        scope: SymbolScope::Dynamic,
        weak: false,
        section: SymbolSection::Undefined,
        flags: SymbolFlags::None,
    });

    // 32-bit protected mode -> 64-bit long mode trampoline
    let mut code: Vec<u8> = Vec::with_capacity(192);
    let mut relocs: Vec<(u64, object::write::SymbolId, i64, u32)> = Vec::new();

    let push_abs32 = |code: &mut Vec<u8>,
                      relocs: &mut Vec<(u64, object::write::SymbolId, i64, u32)>,
                      sym,
                      addend| {
        let off = code.len() as u64;
        code.extend_from_slice(&0u32.to_le_bytes());
        relocs.push((off, sym, addend, elf::R_X86_64_32));
    };

    // cli; cld
    code.extend_from_slice(&[0xfa, 0xfc]);
    // mov esp, __lpp_mb2_stack + BOOT_STACK_SIZE
    code.push(0xbc);
    push_abs32(&mut code, &mut relocs, stack_sym, BOOT_STACK_SIZE as i64);
    // Preserve Multiboot2 magic (eax) and info ptr (ebx) as 64-bit LE stack slots:
    // push 0; push eax; push 0; push ebx  -> in 64-bit mode: pop rsi; pop rdi
    code.extend_from_slice(&[0x6a, 0x00, 0x50, 0x6a, 0x00, 0x53]);

    // Zero PML4 + PDPT + 4x PD (24 KiB = 6144 dwords)
    code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax
    code.push(0xbf); // mov edi, __lpp_mb2_pml4
    push_abs32(&mut code, &mut relocs, pml4_sym, 0);
    code.extend_from_slice(&[0xb9, 0x00, 0x18, 0x00, 0x00]); // mov ecx, 6144
    code.extend_from_slice(&[0xf3, 0xab]); // rep stosd

    // PML4[0] = __lpp_mb2_pdpt | 3 (P|RW)
    code.push(0xb8); // mov eax, __lpp_mb2_pdpt
    push_abs32(&mut code, &mut relocs, pdpt_sym, 0);
    code.extend_from_slice(&[0x83, 0xc8, 0x03]); // or eax, 3
    code.push(0xa3); // mov [__lpp_mb2_pml4], eax
    push_abs32(&mut code, &mut relocs, pml4_sym, 0);

    // PDPT[0..3] = (__lpp_mb2_pd + i*4096) | 3 (identity-maps 0..4 GiB)
    code.push(0xbf); // mov edi, __lpp_mb2_pdpt
    push_abs32(&mut code, &mut relocs, pdpt_sym, 0);
    code.push(0xb8); // mov eax, __lpp_mb2_pd
    push_abs32(&mut code, &mut relocs, pd_sym, 0);
    code.extend_from_slice(&[0x83, 0xc8, 0x03]); // or eax, 3
    code.extend_from_slice(&[0xb9, 0x04, 0x00, 0x00, 0x00]); // mov ecx, 4
    // .pdpt_loop:
    code.extend_from_slice(&[
        0x89, 0x07, // mov [edi], eax
        0x05, 0x00, 0x10, 0x00, 0x00, // add eax, 4096
        0x83, 0xc7, 0x08, // add edi, 8
        0xe2, 0xf4, // loop .pdpt_loop
    ]);

    // Fill 4 * 512 = 2048 PD entries with 2 MiB huge pages (0x83 = P|RW|PS)
    code.push(0xbf); // mov edi, __lpp_mb2_pd
    push_abs32(&mut code, &mut relocs, pd_sym, 0);
    code.extend_from_slice(&[0xb8, 0x83, 0x00, 0x00, 0x00]); // mov eax, 0x83
    code.extend_from_slice(&[0xb9, 0x00, 0x08, 0x00, 0x00]); // mov ecx, 2048
    // .pd_loop:
    code.extend_from_slice(&[
        0x89, 0x07, // mov [edi], eax
        0x05, 0x00, 0x00, 0x20, 0x00, // add eax, 0x200000
        0x83, 0xc7, 0x08, // add edi, 8
        0xe2, 0xf4, // loop .pd_loop
    ]);

    // Load CR3 = __lpp_mb2_pml4
    code.push(0xb8); // mov eax, __lpp_mb2_pml4
    push_abs32(&mut code, &mut relocs, pml4_sym, 0);
    code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, eax

    // Clean FPU/SSE control defaults: CR0.EM=0 (bit 2), CR0.MP=1 (bit 1)
    code.extend_from_slice(&[
        0x0f, 0x20, 0xc0, // mov eax, cr0
        0x83, 0xe0, 0xfb, // and eax, ~4
        0x83, 0xc8, 0x02, // or eax, 2
        0x0f, 0x22, 0xc0, // mov cr0, eax
    ]);

    // Enable PAE (bit 5), OSFXSR (bit 9), OSXMMEXCPT (bit 10) in CR4
    code.extend_from_slice(&[
        0x0f, 0x20, 0xe0, // mov eax, cr4
        0x0d, 0x20, 0x06, 0x00, 0x00, // or eax, 0x620
        0x0f, 0x22, 0xe0, // mov cr4, eax
    ]);

    // Set IA32_EFER.LME (MSR 0xC0000080, bit 8)
    code.extend_from_slice(&[
        0xb9, 0x80, 0x00, 0x00, 0xc0, // mov ecx, 0xC0000080
        0x0f, 0x32, // rdmsr
        0x0d, 0x00, 0x01, 0x00, 0x00, // or eax, 0x100
        0x0f, 0x30, // wrmsr
    ]);

    // Enable paging (CR0.PG) and keep protected mode (CR0.PE)
    code.extend_from_slice(&[
        0x0f, 0x20, 0xc0, // mov eax, cr0
        0x0d, 0x01, 0x00, 0x00, 0x80, // or eax, 0x80000001
        0x0f, 0x22, 0xc0, // mov cr0, eax
    ]);

    // lgdt [__lpp_mb2_gdtr]
    code.extend_from_slice(&[0x0f, 0x01, 0x15]);
    push_abs32(&mut code, &mut relocs, gdtr_sym, 0);

    // Far jump to 64-bit code segment 0x08:__lpp_mb2_long64
    code.push(0xea);
    let far_jmp_target_rel_off = code.len() as u64;
    code.extend_from_slice(&0u32.to_le_bytes());
    code.extend_from_slice(&0x0008_u16.to_le_bytes());

    let long64_off = code.len() as u64;
    // 64-bit mode entry
    code.extend_from_slice(&[
        0x66, 0xb8, 0x10, 0x00, // mov ax, 0x10
        0x8e, 0xd8, // mov ds, ax
        0x8e, 0xc0, // mov es, ax
        0x8e, 0xe0, // mov fs, ax
        0x8e, 0xe8, // mov gs, ax
        0x8e, 0xd0, // mov ss, ax
        0x5e, // pop rsi (Multiboot2 boot info ptr)
        0x5f, // pop rdi (Multiboot2 magic)
        0x48, 0x31, 0xed, // xor rbp, rbp
    ]);
    // call _start
    code.push(0xe8);
    let call_start_rel_off = code.len() as u64;
    code.extend_from_slice(&0u32.to_le_bytes());
    relocs.push((call_start_rel_off, start_sym, -4, elf::R_X86_64_PC32));
    // .halt: cli; hlt; jmp .halt+1
    code.extend_from_slice(&[0xfa, 0xf4, 0xeb, 0xfd]);

    let boot_base = obj.append_section_data(boot, &code, 16);
    let entry_sym = obj.add_symbol(Symbol {
        name: b"__lpp_mb2_entry".to_vec(),
        value: boot_base,
        size: code.len() as u64,
        kind: SymbolKind::Text,
        scope: SymbolScope::Dynamic,
        weak: false,
        section: SymbolSection::Section(boot),
        flags: SymbolFlags::None,
    });
    // Far-jump target is __lpp_mb2_entry + long64_off
    relocs.push((
        far_jmp_target_rel_off,
        entry_sym,
        long64_off as i64,
        elf::R_X86_64_32,
    ));

    for (rel_off, sym, addend, r_type) in relocs {
        obj.add_relocation(
            boot,
            Relocation {
                offset: boot_base + rel_off,
                symbol: sym,
                addend,
                flags: RelocationFlags::Elf { r_type },
            },
        )
        .expect("boot trampoline relocation must succeed");
    }
}
