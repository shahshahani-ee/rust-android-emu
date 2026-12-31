use thiserror::Error;

/// Standard low-memory layout for our x86_64 Linux VM (matches Firecracker/crosvm conventions).
pub const GDT_ADDR: u64 = 0x0000_0500;
pub const IDT_ADDR: u64 = 0x0000_0520;
pub const ZERO_PAGE_ADDR: u64 = 0x0000_7000;
pub const PML4_ADDR: u64 = 0x0000_9000;
pub const PDPT_ADDR: u64 = 0x0000_A000;
pub const PD_BASE_ADDR: u64 = 0x0000_B000; // 4 pages: 0xB000..0xF000 (covers 0..4 GiB via 2 MiB pages)
pub const CMDLINE_ADDR: u64 = 0x0002_0000;
pub const CMDLINE_MAX_SIZE: usize = 0x1000;
pub const EBDA_START: u64 = 0x0009_FC00;
pub const ACPI_RSDP_ADDR: u64 = 0x000E_0000;
pub const KERNEL_LOAD_ADDR: u64 = 0x0100_0000; // 16 MiB (safe for large Android GKI bzImages)
pub const INITRD_DEFAULT_ADDR: u64 = 0x0800_0000; // 128 MiB

pub const ACPI_PM1A_EVT_PORT: u16 = 0x0600;
pub const ACPI_PM1A_CNT_PORT: u16 = 0x0604;
pub const ACPI_PM_TMR_PORT: u16 = 0x0608;
pub const LAPIC_BASE_ADDR: u64 = 0xFEE0_0000;
pub const IOAPIC_BASE_ADDR: u64 = 0xFEC0_0000;

const BZIMAGE_MAGIC: u32 = 0x5372_6448; // "HdrS"
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
const E820_ACPI: u32 = 3;

#[derive(Debug, Error)]
pub enum BootError {
    #[error("Kernel image is too small ({0} bytes) to be a valid x86_64 bzImage")]
    KernelTooSmall(usize),
    #[error("Invalid bzImage magic: expected 0x53726448 ('HdrS'), got 0x{0:08X}")]
    InvalidMagic(u32),
    #[error("Unsupported Linux boot protocol version: 0x{0:04X} (need >= 0x0206)")]
    UnsupportedProtocol(u16),
    #[error("Kernel command line too long ({0} bytes, max {1})")]
    CmdlineTooLong(usize, usize),
    #[error("Memory write failed at GPA 0x{0:016X}: {1}")]
    MemoryWrite(u64, String),
}

pub type Result<T> = std::result::Result<T, BootError>;

/// Memory sink abstraction so `boot-loader` stays decoupled from WHPX and easy to unit-test.
pub trait GuestMemWriter {
    fn write_bytes(&self, gpa: u64, data: &[u8]) -> std::result::Result<(), String>;
    fn low_ram_size(&self) -> u64;
    fn high_ram_size(&self) -> u64;
}

#[derive(Debug, Clone)]
pub struct LoadedKernelInfo {
    pub entry_rip: u64,
    pub zero_page_gpa: u64,
    pub pml4_gpa: u64,
    pub gdt_gpa: u64,
    pub gdt_limit: u16,
    pub protocol_version: u16,
    pub kernel_size: usize,
    pub initrd_gpa: u64,
    pub initrd_size: usize,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct E820Entry {
    addr: u64,
    size: u64,
    kind: u32,
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn write_u16_le(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Load a Linux x86_64 `bzImage`, optional `initrd`, `boot_params`, GDT, identity page tables, and ACPI tables.
pub fn load_linux_bzimage(
    mem: &dyn GuestMemWriter,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
    vcpu_count: u32,
) -> Result<LoadedKernelInfo> {
    if kernel_bytes.len() < 0x260 {
        return Err(BootError::KernelTooSmall(kernel_bytes.len()));
    }

    let magic = read_u32_le(kernel_bytes, 0x202);
    if magic != BZIMAGE_MAGIC {
        return Err(BootError::InvalidMagic(magic));
    }

    let protocol = read_u16_le(kernel_bytes, 0x206);
    if protocol < 0x0206 {
        return Err(BootError::UnsupportedProtocol(protocol));
    }

    let setup_sects = match kernel_bytes[0x1F1] {
        0 => 4usize,
        n => n as usize,
    };
    let payload_offset = (setup_sects + 1) * 512;
    if payload_offset >= kernel_bytes.len() {
        return Err(BootError::KernelTooSmall(kernel_bytes.len()));
    }
    let payload = &kernel_bytes[payload_offset..];

    // Copy kernel protected-mode/64-bit payload at KERNEL_LOAD_ADDR (16 MiB)
    mem.write_bytes(KERNEL_LOAD_ADDR, payload)
        .map_err(|e| BootError::MemoryWrite(KERNEL_LOAD_ADDR, e))?;

    // Copy optional initrd well above the kernel payload (aligned to 4 KiB)
    let (initrd_gpa, initrd_size) = if let Some(initrd) = initrd_bytes {
        let min_after_kernel = (KERNEL_LOAD_ADDR + payload.len() as u64 + 0x00FF_FFFF) & !0x00FF_FFFF;
        let addr = INITRD_DEFAULT_ADDR.max(min_after_kernel);
        mem.write_bytes(addr, initrd)
            .map_err(|e| BootError::MemoryWrite(addr, e))?;
        (addr, initrd.len())
    } else {
        (0, 0)
    };

    // Write null-terminated command line
    if cmdline.len() + 1 > CMDLINE_MAX_SIZE {
        return Err(BootError::CmdlineTooLong(cmdline.len(), CMDLINE_MAX_SIZE));
    }
    let mut cmd_buf = vec![0u8; cmdline.len() + 1];
    cmd_buf[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
    mem.write_bytes(CMDLINE_ADDR, &cmd_buf)
        .map_err(|e| BootError::MemoryWrite(CMDLINE_ADDR, e))?;

    // Build Linux boot_params ("zero page", 4096 bytes)
    let mut zero_page = [0u8; 4096];
    // Copy setup_header from bzImage [0x1F1 .. min(0x202 + jump_len, 0x290)]
    let hdr_end = (0x202 + kernel_bytes[0x201] as usize).min(0x290).min(kernel_bytes.len());
    zero_page[0x1F1..hdr_end].copy_from_slice(&kernel_bytes[0x1F1..hdr_end]);

    // acpi_rsdp_addr at offset 0x070 (Linux 4.19+ boot_params)
    write_u64_le(&mut zero_page, 0x070, ACPI_RSDP_ADDR);

    // setup_header fields:
    zero_page[0x210] = 0xFF; // type_of_loader = undefined
    zero_page[0x211] |= 0x80 | 0x40; // loadflags: CAN_USE_HEAP | KEEP_SEGMENTS
    write_u32_le(&mut zero_page, 0x214, KERNEL_LOAD_ADDR as u32); // code32_start
    write_u32_le(&mut zero_page, 0x218, initrd_gpa as u32); // ramdisk_image
    write_u32_le(&mut zero_page, 0x21C, initrd_size as u32); // ramdisk_size
    write_u16_le(&mut zero_page, 0x224, 0xFE00); // heap_end_ptr
    write_u32_le(&mut zero_page, 0x228, CMDLINE_ADDR as u32); // cmd_line_ptr
    write_u32_le(&mut zero_page, 0x238, cmdline.len() as u32); // cmdline_size

    // e820 memory map (entries start at offset 0x2D0, count at 0x1E8)
    let mut e820 = vec![
        E820Entry {
            addr: 0,
            size: EBDA_START,
            kind: E820_RAM,
        },
        E820Entry {
            addr: EBDA_START,
            size: 0x000A_0000 - EBDA_START,
            kind: E820_RESERVED,
        },
        E820Entry {
            addr: ACPI_RSDP_ADDR,
            size: 0x0002_0000, // 0xE0000..0x100000 ACPI tables & BIOS ROM area
            kind: E820_ACPI,
        },
        E820Entry {
            addr: 0x0010_0000,
            size: mem.low_ram_size().saturating_sub(0x0010_0000),
            kind: E820_RAM,
        },
    ];
    if mem.high_ram_size() > 0 {
        e820.push(E820Entry {
            addr: 0x1_0000_0000,
            size: mem.high_ram_size(),
            kind: E820_RAM,
        });
    }
    zero_page[0x1E8] = e820.len() as u8;
    for (i, entry) in e820.iter().enumerate() {
        let off = 0x2D0 + i * 20;
        write_u64_le(&mut zero_page, off, entry.addr);
        write_u64_le(&mut zero_page, off + 8, entry.size);
        write_u32_le(&mut zero_page, off + 16, entry.kind);
    }

    mem.write_bytes(ZERO_PAGE_ADDR, &zero_page)
        .map_err(|e| BootError::MemoryWrite(ZERO_PAGE_ADDR, e))?;

    // Set up GDT (4 entries: null, 64-bit code, 64-bit data, 64-bit TSS)
    let gdt: [u64; 4] = [
        0x0000_0000_0000_0000, // 0x00: Null
        0x00AF_9B00_0000_FFFF, // 0x08: 64-bit Code (L=1, G=1, P=1, S=1, Type=0xB)
        0x00CF_9300_0000_FFFF, // 0x10: 64-bit Data (D/B=1, G=1, P=1, S=1, Type=0x3)
        0x0000_8B00_0000_FFFF, // 0x18: 64-bit Busy TSS
    ];
    let mut gdt_bytes = [0u8; 32];
    for (i, entry) in gdt.iter().enumerate() {
        gdt_bytes[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_le_bytes());
    }
    mem.write_bytes(GDT_ADDR, &gdt_bytes)
        .map_err(|e| BootError::MemoryWrite(GDT_ADDR, e))?;

    // Build 4-level identity page tables covering 0..4 GiB using 2 MiB huge pages
    setup_identity_page_tables(mem)?;

    // Build minimal ACPI tables (RSDP, XSDT, FADT, MADT, DSDT) at ACPI_RSDP_ADDR
    write_acpi_tables(mem, vcpu_count)?;

    // Direct 64-bit entry into Linux x86_64 kernel: startup_64 is at KERNEL_LOAD_ADDR + 0x200
    Ok(LoadedKernelInfo {
        entry_rip: KERNEL_LOAD_ADDR + 0x200,
        zero_page_gpa: ZERO_PAGE_ADDR,
        pml4_gpa: PML4_ADDR,
        gdt_gpa: GDT_ADDR,
        gdt_limit: (gdt_bytes.len() - 1) as u16,
        protocol_version: protocol,
        kernel_size: payload.len(),
        initrd_gpa,
        initrd_size,
    })
}

fn setup_identity_page_tables(mem: &dyn GuestMemWriter) -> Result<()> {
    // PML4[0] -> PDPT (Present | Writable)
    let mut pml4 = [0u8; 4096];
    write_u64_le(&mut pml4, 0, PDPT_ADDR | 0x3);
    mem.write_bytes(PML4_ADDR, &pml4)
        .map_err(|e| BootError::MemoryWrite(PML4_ADDR, e))?;

    // PDPT[0..4] -> 4 Page Directories (covering 4 GiB total)
    let mut pdpt = [0u8; 4096];
    for i in 0..4u64 {
        let pd_addr = PD_BASE_ADDR + i * 0x1000;
        write_u64_le(&mut pdpt, (i as usize) * 8, pd_addr | 0x3);
    }
    mem.write_bytes(PDPT_ADDR, &pdpt)
        .map_err(|e| BootError::MemoryWrite(PDPT_ADDR, e))?;

    // Each PD has 512 × 2 MiB huge page entries (Present | Writable | PS=0x80)
    for gb in 0..4u64 {
        let mut pd = [0u8; 4096];
        for i in 0..512u64 {
            let phys = (gb << 30) + (i << 21);
            write_u64_le(&mut pd, (i as usize) * 8, phys | 0x83);
        }
        let pd_addr = PD_BASE_ADDR + gb * 0x1000;
        mem.write_bytes(pd_addr, &pd)
            .map_err(|e| BootError::MemoryWrite(pd_addr, e))?;
    }
    Ok(())
}

fn acpi_checksum(data: &[u8]) -> u8 {
    let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

fn finalize_sdt(table: &mut [u8], sig: &[u8; 4], rev: u8) {
    let len = table.len() as u32;
    table[0..4].copy_from_slice(sig);
    write_u32_le(table, 4, len);
    table[8] = rev;
    table[9] = 0; // checksum placeholder
    table[10..16].copy_from_slice(b"RSTEMU"); // OEM ID
    table[16..24].copy_from_slice(b"ANDROID "); // OEM Table ID
    write_u32_le(table, 24, 1); // OEM Revision
    table[28..32].copy_from_slice(b"RUST"); // Creator ID
    write_u32_le(table, 32, 1); // Creator Revision
    table[9] = acpi_checksum(table);
}

fn aml_pkg_len(body_len: usize) -> Vec<u8> {
    let total = body_len + 1;
    if total < 64 {
        vec![total as u8]
    } else {
        let total2 = body_len + 2;
        vec![0x40 | ((total2 & 0x0F) as u8), ((total2 >> 4) & 0xFF) as u8]
    }
}

/// Build AML DSDT declaring `\_SB.GFPP` (`_HID = "GFSH0003"`, MMIO `0xD00F_0000` 4 KiB, GSI 18)
/// so Android's `goldfish_pipe.ko` probes `/dev/goldfish_pipe` automatically.
fn build_dsdt() -> Vec<u8> {
    // _CRS resource template: Memory32Fixed + Extended Interrupt + EndTag
    let mut crs_bytes = Vec::new();
    // Memory32Fixed (ReadWrite=1, base=0xD00F0000, len=0x1000)
    crs_bytes.push(0x86);
    crs_bytes.extend_from_slice(&9u16.to_le_bytes());
    crs_bytes.push(0x01);
    crs_bytes.extend_from_slice(&0xD00F_0000u32.to_le_bytes());
    crs_bytes.extend_from_slice(&0x0000_1000u32.to_le_bytes());
    // Extended Interrupt Descriptor (Consumer|Edge|ActiveHigh|Shared = 0x0B, count=1, GSI=18)
    crs_bytes.push(0x89);
    crs_bytes.extend_from_slice(&6u16.to_le_bytes());
    crs_bytes.push(0x0B);
    crs_bytes.push(0x01);
    crs_bytes.extend_from_slice(&18u32.to_le_bytes());
    // EndTag
    crs_bytes.push(0x79);
    crs_bytes.push(0x00);

    // Buffer(crs_bytes.len()) { crs_bytes }
    let mut buf_inner = Vec::new();
    buf_inner.push(0x0A); // BytePrefix
    buf_inner.push(crs_bytes.len() as u8);
    buf_inner.extend_from_slice(&crs_bytes);
    let mut buf_op = vec![0x11]; // BufferOp
    buf_op.extend_from_slice(&aml_pkg_len(buf_inner.len()));
    buf_op.extend_from_slice(&buf_inner);

    // Device (GFPP) body
    let mut dev_body = Vec::new();
    dev_body.extend_from_slice(b"GFPP");
    // Name (_HID, "GFSH0003")
    dev_body.push(0x08);
    dev_body.extend_from_slice(b"_HID");
    dev_body.push(0x0D);
    dev_body.extend_from_slice(b"GFSH0003\0");
    // Name (_CRS, Buffer { ... })
    dev_body.push(0x08);
    dev_body.extend_from_slice(b"_CRS");
    dev_body.extend_from_slice(&buf_op);

    let mut dev_op = vec![0x5B, 0x82]; // ExtOpPrefix + DeviceOp
    dev_op.extend_from_slice(&aml_pkg_len(dev_body.len()));
    dev_op.extend_from_slice(&dev_body);

    // Device (PCI0) { Name (_HID, EisaId("PNP0A03")), Name (_UID, 0), Name (_BBN, 0), Name (_SEG, 0) }
    let mut pci_body = Vec::new();
    pci_body.extend_from_slice(b"PCI0");
    // Name (_HID, 0x030AD041) -> EisaId("PNP0A03")
    pci_body.push(0x08);
    pci_body.extend_from_slice(b"_HID");
    pci_body.push(0x0C); // DWordPrefix
    pci_body.extend_from_slice(&0x030A_D041u32.to_le_bytes());
    // Name (_UID, 0)
    pci_body.push(0x08);
    pci_body.extend_from_slice(b"_UID");
    pci_body.push(0x00); // ZeroOp
    // Name (_BBN, 0)
    pci_body.push(0x08);
    pci_body.extend_from_slice(b"_BBN");
    pci_body.push(0x00); // ZeroOp
    // Name (_SEG, 0)
    pci_body.push(0x08);
    pci_body.extend_from_slice(b"_SEG");
    pci_body.push(0x00); // ZeroOp

    let mut pci_op = vec![0x5B, 0x82];
    pci_op.extend_from_slice(&aml_pkg_len(pci_body.len()));
    pci_op.extend_from_slice(&pci_body);

    // Scope (\_SB_) { Device (PCI0) { ... } Device (GFPP) { ... } }
    let mut scope_body = Vec::new();
    scope_body.extend_from_slice(b"\\_SB_");
    scope_body.extend_from_slice(&pci_op);
    scope_body.extend_from_slice(&dev_op);

    let mut scope_op = vec![0x10]; // ScopeOp
    scope_op.extend_from_slice(&aml_pkg_len(scope_body.len()));
    scope_op.extend_from_slice(&scope_body);

    let mut dsdt = vec![0u8; 36];
    dsdt.extend_from_slice(&scope_op);
    finalize_sdt(&mut dsdt, b"DSDT", 2);
    dsdt
}

fn write_acpi_tables(mem: &dyn GuestMemWriter, vcpu_count: u32) -> Result<()> {
    let rsdp_addr = ACPI_RSDP_ADDR; // 0xE0000 (36 bytes)
    let xsdt_addr = ACPI_RSDP_ADDR + 0x0100; // 0xE0100
    let fadt_addr = ACPI_RSDP_ADDR + 0x0200; // 0xE0200
    let dsdt_addr = ACPI_RSDP_ADDR + 0x0400; // 0xE0400
    let madt_addr = ACPI_RSDP_ADDR + 0x0600; // 0xE0600

    // 1. DSDT declaring ACPI GFSH0003 (goldfish_pipe)
    let dsdt = build_dsdt();
    mem.write_bytes(dsdt_addr, &dsdt)
        .map_err(|e| BootError::MemoryWrite(dsdt_addr, e))?;

    // 2. FADT (ACPI 2.0+, 244 bytes) with SCI IRQ 9 and PM1a EVT/CNT + PM Timer at 0x600..0x60B
    let mut fadt = [0u8; 244];
    write_u32_le(&mut fadt, 40, dsdt_addr as u32); // DSDT (32-bit)
    write_u16_le(&mut fadt, 46, 9); // SCI_INT = IRQ 9 (avoids IRQ 0 timer collision!)
    write_u32_le(&mut fadt, 56, ACPI_PM1A_EVT_PORT as u32); // PM1a_EVT_BLK
    write_u32_le(&mut fadt, 64, ACPI_PM1A_CNT_PORT as u32); // PM1a_CNT_BLK
    write_u32_le(&mut fadt, 76, ACPI_PM_TMR_PORT as u32); // PM_TMR_BLK
    fadt[88] = 4; // PM1_EVT_LEN = 4 bytes
    fadt[89] = 2; // PM1_CNT_LEN = 2 bytes
    fadt[91] = 4; // PM_TMR_LEN = 4 bytes
    // Flags (offset 112): WBINVD (bit 0) | PROC_C1 (bit 2) | PWR_BUTTON (bit 4) | SLP_BUTTON (bit 5) | TMR_VAL_EXT (bit 8, 32-bit PM timer)
    write_u32_le(&mut fadt, 112, (1 << 0) | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 8));
    write_u64_le(&mut fadt, 140, dsdt_addr); // X_DSDT
    // X_PM1a_EVT_BLK (offset 148)
    fadt[148] = 1;
    fadt[149] = 32;
    fadt[151] = 2;
    write_u64_le(&mut fadt, 152, ACPI_PM1A_EVT_PORT as u64);
    // X_PM1a_CNT_BLK (offset 172)
    fadt[172] = 1;
    fadt[173] = 16;
    fadt[175] = 2;
    write_u64_le(&mut fadt, 176, ACPI_PM1A_CNT_PORT as u64);
    // X_PM_TMR_BLK (offset 208)
    fadt[208] = 1;
    fadt[209] = 32;
    fadt[210] = 0;
    fadt[211] = 3;
    write_u64_le(&mut fadt, 212, ACPI_PM_TMR_PORT as u64);
    finalize_sdt(&mut fadt, b"FACP", 4);
    mem.write_bytes(fadt_addr, &fadt)
        .map_err(|e| BootError::MemoryWrite(fadt_addr, e))?;

    // 3. MADT ("APIC") describing LAPIC + vCPUs + IOAPIC
    let mut madt = Vec::with_capacity(128);
    madt.resize(44, 0);
    write_u32_le(&mut madt, 36, LAPIC_BASE_ADDR as u32); // Local Interrupt Controller Address
    write_u32_le(&mut madt, 40, 1); // Flags: PCAT_COMPAT (dual 8259 PICs present)
    // Processor Local APIC entries (type 0, len 8)
    for cpu in 0..vcpu_count {
        madt.push(0); // Type: Processor Local APIC
        madt.push(8); // Length
        madt.push(cpu as u8); // ACPI Processor UID
        madt.push(cpu as u8); // APIC ID
        madt.extend_from_slice(&1u32.to_le_bytes()); // Flags: Enabled
    }
    // I/O APIC entry (type 1, len 12)
    madt.push(1); // Type: I/O APIC
    madt.push(12); // Length
    madt.push(0); // I/O APIC ID
    madt.push(0); // Reserved
    madt.extend_from_slice(&(IOAPIC_BASE_ADDR as u32).to_le_bytes());
    madt.extend_from_slice(&0u32.to_le_bytes()); // Global System Interrupt Base = 0
    finalize_sdt(&mut madt, b"APIC", 3);
    mem.write_bytes(madt_addr, &madt)
        .map_err(|e| BootError::MemoryWrite(madt_addr, e))?;

    // 4. XSDT listing FADT and MADT
    let mut xsdt = [0u8; 36 + 16];
    write_u64_le(&mut xsdt, 36, fadt_addr);
    write_u64_le(&mut xsdt, 44, madt_addr);
    finalize_sdt(&mut xsdt, b"XSDT", 1);
    mem.write_bytes(xsdt_addr, &xsdt)
        .map_err(|e| BootError::MemoryWrite(xsdt_addr, e))?;

    // 5. RSDP v2 (36 bytes) at 0xE0000
    let mut rsdp = [0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"RSTEMU");
    rsdp[15] = 2; // Revision 2 (ACPI 2.0+)
    write_u32_le(&mut rsdp, 16, xsdt_addr as u32); // RsdtAddress (fallback)
    write_u32_le(&mut rsdp, 20, 36); // Length
    write_u64_le(&mut rsdp, 24, xsdt_addr); // XsdtAddress
    rsdp[8] = acpi_checksum(&rsdp[0..20]); // v1 checksum
    rsdp[32] = acpi_checksum(&rsdp[0..36]); // extended checksum
    mem.write_bytes(rsdp_addr, &rsdp)
        .map_err(|e| BootError::MemoryWrite(rsdp_addr, e))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct VecMem(RefCell<Vec<u8>>);

    impl GuestMemWriter for VecMem {
        fn write_bytes(&self, gpa: u64, data: &[u8]) -> std::result::Result<(), String> {
            let mut m = self.0.borrow_mut();
            let start = gpa as usize;
            let end = start + data.len();
            if end > m.len() {
                return Err(format!("OOB write: 0x{gpa:X}+{}", data.len()));
            }
            m[start..end].copy_from_slice(data);
            Ok(())
        }
        fn low_ram_size(&self) -> u64 {
            self.0.borrow().len() as u64
        }
        fn high_ram_size(&self) -> u64 {
            0
        }
    }

    #[test]
    fn loads_synthetic_bzimage_and_valid_acpi_checksums() {
        let mem = VecMem(RefCell::new(vec![0u8; 32 * 1024 * 1024]));
        // Build minimal synthetic bzImage (setup_sects=1 -> payload at 1024)
        let mut bz = vec![0u8; 2048];
        bz[0x1F1] = 1;
        bz[0x201] = 0x50;
        write_u32_le(&mut bz, 0x202, BZIMAGE_MAGIC);
        write_u16_le(&mut bz, 0x206, 0x020F);
        bz[1024..1028].copy_from_slice(&[0x90, 0x90, 0x90, 0xF4]);

        let info = load_linux_bzimage(&mem, &bz, None, "console=ttyS0", 1).unwrap();
        assert_eq!(info.entry_rip, KERNEL_LOAD_ADDR + 0x200);
        assert_eq!(info.protocol_version, 0x020F);

        let ram = mem.0.borrow();
        // Verify RSDP v1 and v2 checksums sum to 0
        let rsdp = &ram[ACPI_RSDP_ADDR as usize..ACPI_RSDP_ADDR as usize + 36];
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(rsdp[0..20].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
        assert_eq!(rsdp[0..36].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
    }
}
