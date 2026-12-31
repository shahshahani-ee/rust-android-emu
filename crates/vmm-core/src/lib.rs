mod apk;
mod memory;
mod orientation;

use anyhow::{Context, Result};
use apk::{ApkInstaller, GUEST_ADB_NET_BOOTSTRAP_CMD};
use boot_loader::{
    load_linux_bzimage, GuestMemWriter, ACPI_PM1A_CNT_PORT, ACPI_PM1A_EVT_PORT, ACPI_PM_TMR_PORT,
};
use bt_bridge::VirtualBleController;
use devices::ioapic::{IOAPIC_BASE, IOAPIC_SIZE};
use devices::serial::{COM1_BASE, COM1_IRQ};
use devices::{
    AddressSpaceMemory, GoldfishAddressSpace, GoldfishPipe, IoApic, IrqSink, PciBus, PipeGuestMem,
    PlatformDevices, Serial16550, GOLDFISH_AS_DEFAULT_AREA_GPA, GOLDFISH_AS_DEFAULT_AREA_SIZE,
    GOLDFISH_PIPE_GSI, GOLDFISH_PIPE_MMIO_BASE, GOLDFISH_PIPE_MMIO_SIZE,
};
use display::{logical_window_size_for_rotation, DisplayRotation, HostInputEvent, SharedFramebuffer};
use net_stack::{UserNetStack, GUEST_MAC};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use virtio::input::{ABS_MAX, ABS_X, ABS_Y, BTN_TOUCH, EV_ABS, EV_KEY, EV_SYN, SYN_REPORT};
use virtio::{
    FrameCallback, GfxstreamBackend, NetTxCallback, VirtioBalloon, VirtioBlk, VirtioConsole, VirtioGpu,
    VirtioInput, VirtioInputEvent, VirtioIrqSender, VirtioMem, VirtioNet, VirtioPciDevice,
    VirtioRng, VirtioVsock,
};
use whpx_backend::{
    internal_activity_reg, reg64, seg_reg, table_reg, CpuidResult, GuestMemory, HostMemRegion,
    TriggerMode, VcpuStopReason, VmExitHandler, WhpxPartition, WhpxVcpu,
    WHvRegisterInternalActivityState, WHvX64RegisterCr0, WHvX64RegisterCr3, WHvX64RegisterCr4,
    WHvX64RegisterCs, WHvX64RegisterDs, WHvX64RegisterEfer, WHvX64RegisterEs, WHvX64RegisterFs,
    WHvX64RegisterGdtr, WHvX64RegisterGs, WHvX64RegisterIdtr, WHvX64RegisterLdtr,
    WHvX64RegisterRflags, WHvX64RegisterRip, WHvX64RegisterRsi, WHvX64RegisterRsp,
    WHvX64RegisterSs, WHvX64RegisterTr,
};

#[derive(Debug, Clone)]
pub struct DiskConfig {
    pub path: PathBuf,
    pub read_only: bool,
    pub pci_slot: u8,
    pub serial_id: String,
}

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub kernel_path: PathBuf,
    pub initrd_path: Option<PathBuf>,
    pub cmdline: String,
    pub ram_mb: usize,
    pub vcpu_count: u32,
    pub disks: Vec<DiskConfig>,
    pub display_width: u32,
    pub display_height: u32,
    pub gfxstream_lib_dir: Option<PathBuf>,
    pub adb_port: u16,
    /// Adds a simulated Bluetooth heart-rate sensor that needs pairing.
    pub bt_test_device: bool,
    pub adb_path: Option<PathBuf>,
    pub install_apk: Option<PathBuf>,
    pub headless: bool,
    pub interactive_console: bool,
    pub max_seconds: Option<u64>,
    pub shell_cmd: Option<String>,
}

struct GuestMemoryAdapter {
    mem: Arc<GuestMemory>,
    /// Optional Goldfish Address Space BAR1 region (`(host_mem, live_base_gpa)`) so
    /// VirtIO-GPU can read CPU-rendered Gralloc3 buffers directly from BAR1.
    as_area: Arc<OnceLock<(Arc<HostMemRegion>, Arc<AtomicU64>)>>,
}

impl GuestMemoryAdapter {
    fn new(mem: Arc<GuestMemory>) -> Self {
        Self {
            mem,
            as_area: Arc::new(OnceLock::new()),
        }
    }

    fn set_address_space_area(&self, area: Arc<HostMemRegion>, base_gpa: Arc<AtomicU64>) {
        let _ = self.as_area.set((area, base_gpa));
    }

    fn as_area_offset(&self, gpa: u64, len: usize) -> Option<(&HostMemRegion, usize)> {
        let (area, base_atomic) = self.as_area.get()?;
        let base = base_atomic.load(Ordering::Acquire);
        let off = gpa.checked_sub(base)?;
        let end = off.checked_add(len as u64)?;
        if end <= area.size() as u64 {
            Some((area.as_ref(), off as usize))
        } else {
            None
        }
    }
}

impl GuestMemWriter for GuestMemoryAdapter {
    fn write_bytes(&self, gpa: u64, data: &[u8]) -> std::result::Result<(), String> {
        self.mem.write_slice(gpa, data).map_err(|e| e.to_string())
    }
    fn low_ram_size(&self) -> u64 {
        self.mem.low_ram_size()
    }
    fn high_ram_size(&self) -> u64 {
        self.mem.high_ram_size()
    }
}

impl VirtioMem for GuestMemoryAdapter {
    fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> std::result::Result<(), String> {
        if let Ok(()) = self.mem.read_slice(gpa, buf) {
            return Ok(());
        }
        if let Some((area, off)) = self.as_area_offset(gpa, buf.len()) {
            if area.read_range(off, buf) {
                return Ok(());
            }
        }
        Err(format!("Out of bounds read_slice gpa=0x{gpa:016X} len={}", buf.len()))
    }
    fn write_slice(&self, gpa: u64, data: &[u8]) -> std::result::Result<(), String> {
        if let Ok(()) = self.mem.write_slice(gpa, data) {
            return Ok(());
        }
        if let Some((area, off)) = self.as_area_offset(gpa, data.len()) {
            if area.write_range(off, data) {
                return Ok(());
            }
        }
        Err(format!("Out of bounds write_slice gpa=0x{gpa:016X} len={}", data.len()))
    }
    fn gpa_to_host_ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        if let Some(ptr) = self.mem.gpa_to_host_ptr(gpa, len) {
            return Some(ptr);
        }
        let (area, off) = self.as_area_offset(gpa, len)?;
        area.ptr_at(off, len)
    }
}

impl PipeGuestMem for GuestMemoryAdapter {
    fn read_guest(&self, gpa: u64, buf: &mut [u8]) -> std::result::Result<(), String> {
        self.mem.read_slice(gpa, buf).map_err(|e| e.to_string())
    }
    fn write_guest(&self, gpa: u64, data: &[u8]) -> std::result::Result<(), String> {
        self.mem.write_slice(gpa, data).map_err(|e| e.to_string())
    }
}

struct WhpxIrqSink(Arc<WhpxPartition>);

impl IrqSink for WhpxIrqSink {
    fn deliver_irq(
        &self,
        destination: u32,
        vector: u8,
        delivery_mode: u8,
        dest_logical: bool,
        level_triggered: bool,
    ) {
        let mode = if level_triggered {
            TriggerMode::Level
        } else {
            TriggerMode::Edge
        };
        if let Err(e) =
            self.0
                .request_interrupt(destination, vector, delivery_mode, dest_logical, mode)
        {
            log::warn!(
                "WHvRequestInterrupt(dest=0x{destination:X}, logical={dest_logical}, mode={delivery_mode}, vec=0x{vector:02X}) failed: {e}"
            );
        }
    }
}

struct WhpxVirtioIrq {
    partition: Arc<WhpxPartition>,
    ioapic: Arc<IoApic>,
    sink: WhpxIrqSink,
}

impl VirtioIrqSender for WhpxVirtioIrq {
    fn send_msix(&self, msg_addr: u64, msg_data: u32) {
        let dest = ((msg_addr >> 12) & 0xFF) as u32;
        let dest_logical = ((msg_addr >> 2) & 1) != 0;
        let vector = (msg_data & 0xFF) as u8;
        let delivery_mode = ((msg_data >> 8) & 0x7) as u8;
        if let Err(e) = self.partition.request_interrupt(
            dest,
            vector,
            delivery_mode,
            dest_logical,
            TriggerMode::Edge,
        ) {
            log::warn!("MSI-X WHvRequestInterrupt(vec=0x{vector:02X}) failed: {e}");
        }
    }

    fn send_legacy_gsi(&self, gsi: u8) {
        self.ioapic.raise_irq(gsi, &self.sink);
    }
}

struct FbCallback(Arc<SharedFramebuffer>);

impl FrameCallback for FbCallback {
    fn on_frame(&self, width: u32, height: u32, pixels_xrgb: &[u32]) {
        self.0.update(width, height, pixels_xrgb);
    }
}

struct NetTxForwarder(Arc<OnceLock<UserNetStack>>);

impl NetTxCallback for NetTxForwarder {
    fn on_tx_frame(&self, frame: Vec<u8>) {
        if let Some(stack) = self.0.get() {
            stack.push_guest_tx_frame(frame);
        }
    }
}

struct WhpxAddressSpaceMem {
    partition: Arc<WhpxPartition>,
    guest_mem: Arc<GuestMemory>,
    area_ram: Arc<HostMemRegion>,
    mapped_gpa: Arc<AtomicU64>,
}

impl AddressSpaceMemory for WhpxAddressSpaceMem {
    fn read_guest(&self, gpa: u64, buf: &mut [u8]) -> std::result::Result<(), String> {
        self.guest_mem.read_slice(gpa, buf).map_err(|e| e.to_string())
    }

    fn write_guest(&self, gpa: u64, data: &[u8]) -> std::result::Result<(), String> {
        self.guest_mem.write_slice(gpa, data).map_err(|e| e.to_string())
    }

    fn zero_area(&self, offset: u64, len: u64) {
        self.area_ram.zero_range(offset as usize, len as usize);
    }

    fn remap_area(&self, old_gpa: u64, new_gpa: u64) -> std::result::Result<(), String> {
        let size = self.area_ram.size() as u64;
        self.partition
            .unmap_gpa_range(old_gpa, size)
            .map_err(|e| e.to_string())?;
        unsafe {
            self.partition
                .map_gpa_range(self.area_ram.as_mut_ptr(), new_gpa, size)
                .map_err(|e| e.to_string())?;
        }
        self.mapped_gpa.store(new_gpa, Ordering::Release);
        Ok(())
    }
}

struct DeviceBus {
    vcpu_count: u32,
    serial: Serial16550,
    ioapic: Arc<IoApic>,
    platform: PlatformDevices,
    pci: PciBus,
    goldfish_pipe: GoldfishPipe,
    irq_sink: WhpxIrqSink,
}

impl DeviceBus {
    fn new(
        vcpu_count: u32,
        partition: Arc<WhpxPartition>,
        ioapic: Arc<IoApic>,
        pci: PciBus,
        goldfish_pipe: GoldfishPipe,
    ) -> Self {
        Self {
            vcpu_count,
            serial: Serial16550::new(),
            ioapic,
            platform: PlatformDevices::new(
                ACPI_PM1A_EVT_PORT,
                ACPI_PM1A_CNT_PORT,
                ACPI_PM_TMR_PORT,
            ),
            pci,
            goldfish_pipe,
            irq_sink: WhpxIrqSink(partition),
        }
    }

    fn raise_gsi(&self, pin: u8) {
        self.ioapic.raise_irq(pin, &self.irq_sink);
    }
}

impl VmExitHandler for DeviceBus {
    fn io_read(&self, port: u16, size: u16) -> u32 {
        if (COM1_BASE..COM1_BASE + 8).contains(&port) {
            return self.serial.read(port - COM1_BASE) as u32;
        }
        if let Some(v) = self.platform.io_read(port) {
            return v;
        }
        if let Some(v) = self.pci.io_read(port, size) {
            return v;
        }
        0xFFFF_FFFF
    }

    fn io_write(&self, port: u16, size: u16, data: u32) {
        if (COM1_BASE..COM1_BASE + 8).contains(&port) {
            if self.serial.write(port - COM1_BASE, data as u8) {
                self.raise_gsi(COM1_IRQ);
            }
            return;
        }
        if self.platform.io_write(port, data) {
            return;
        }
        if self.pci.io_write(port, size, data) {
            return;
        }
    }

    fn mmio_read(&self, gpa: u64, data: &mut [u8]) {
        if (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE).contains(&gpa) {
            let val = self.ioapic.mmio_read(gpa - IOAPIC_BASE);
            let bytes = val.to_le_bytes();
            let n = data.len().min(4);
            data[..n].copy_from_slice(&bytes[..n]);
            return;
        }
        if (GOLDFISH_PIPE_MMIO_BASE..GOLDFISH_PIPE_MMIO_BASE + GOLDFISH_PIPE_MMIO_SIZE)
            .contains(&gpa)
        {
            self.goldfish_pipe
                .mmio_read(gpa - GOLDFISH_PIPE_MMIO_BASE, data);
            return;
        }
        if self.pci.mmio_read(gpa, data) {
            return;
        }
        data.fill(0xFF);
    }

    fn mmio_write(&self, gpa: u64, data: &[u8]) {
        if (IOAPIC_BASE..IOAPIC_BASE + IOAPIC_SIZE).contains(&gpa) {
            let mut bytes = [0u8; 4];
            let n = data.len().min(4);
            bytes[..n].copy_from_slice(&data[..n]);
            self.ioapic
                .mmio_write(gpa - IOAPIC_BASE, u32::from_le_bytes(bytes));
            return;
        }
        if (GOLDFISH_PIPE_MMIO_BASE..GOLDFISH_PIPE_MMIO_BASE + GOLDFISH_PIPE_MMIO_SIZE)
            .contains(&gpa)
        {
            if self
                .goldfish_pipe
                .mmio_write(gpa - GOLDFISH_PIPE_MMIO_BASE, data)
            {
                self.raise_gsi(GOLDFISH_PIPE_GSI);
            }
            return;
        }
        let _ = self.pci.mmio_write(gpa, data);
    }

    fn cpuid(&self, vp_index: u32, leaf: u32, _subleaf: u32, mut default: CpuidResult) -> CpuidResult {
        match leaf {
            0x0000_0001 => {
                // Report accurate per-vCPU Initial APIC ID and logical processor count for SMP
                default.ebx = (default.ebx & 0x0000_FFFF)
                    | ((self.vcpu_count & 0xFF) << 16)
                    | ((vp_index & 0xFF) << 24);
                if self.vcpu_count > 1 {
                    default.edx |= 1 << 28; // HTT bit for logical CPU count in EBX[23:16]
                }
                // Expose Hypervisor Present (bit 31); hide x2APIC (bit 21) & TSC-Deadline (bit 24)
                default.ecx |= 1 << 31;
                default.ecx &= !((1 << 21) | (1 << 24));
                default
            }
            0x4000_0000 => CpuidResult {
                eax: 0x4000_0000,
                ebx: u32::from_le_bytes(*b"Rust"),
                ecx: u32::from_le_bytes(*b"Andr"),
                edx: u32::from_le_bytes(*b"oidV"),
            },
            0x4000_0001..=0x4000_00FF => CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            },
            _ => default,
        }
    }

    fn msr_read(&self, msr: u32) -> u64 {
        log::trace!("RDMSR unhandled 0x{msr:08X} -> 0");
        0
    }

    fn msr_write(&self, msr: u32, val: u64) {
        log::trace!("WRMSR unhandled 0x{msr:08X} = 0x{val:016X}");
    }

    fn apic_eoi(&self, _vector: u32) {}
}

pub fn run_vm(config: VmConfig) -> Result<()> {
    let vcpu_count = config.vcpu_count.clamp(1, 16);
    let ram_bytes = config
        .ram_mb
        .checked_mul(1024 * 1024)
        .context("RAM size overflow")?;
    log::info!(
        "Creating WHPX VM: {} MiB RAM, {} vCPU(s), {} disk(s), display={}x{} ({})",
        config.ram_mb,
        vcpu_count,
        config.disks.len(),
        config.display_width,
        config.display_height,
        if config.headless { "headless" } else { "windowed" }
    );

    let memory = Arc::new(GuestMemory::new(ram_bytes)?);
    let partition = Arc::new(WhpxPartition::new(vcpu_count, Arc::clone(&memory))?);

    let kernel_bytes = fs::read(&config.kernel_path)
        .with_context(|| format!("Failed to read kernel at {:?}", config.kernel_path))?;
    let initrd_bytes = match &config.initrd_path {
        Some(p) => Some(fs::read(p).with_context(|| format!("Failed to read initrd at {p:?}"))?),
        None => None,
    };

    let mem_adapter = Arc::new(GuestMemoryAdapter::new(Arc::clone(&memory)));
    let boot_info = load_linux_bzimage(
        mem_adapter.as_ref(),
        &kernel_bytes,
        initrd_bytes.as_deref(),
        &config.cmdline,
        vcpu_count,
    )?;

    log::info!(
        "Loaded bzImage: protocol=0x{:04X}, kernel={} KiB, initrd={} KiB @ 0x{:X}, entry RIP=0x{:X}",
        boot_info.protocol_version,
        boot_info.kernel_size / 1024,
        boot_info.initrd_size / 1024,
        boot_info.initrd_gpa,
        boot_info.entry_rip
    );

    // Both now live in guest memory
    drop((kernel_bytes, initrd_bytes));

    // Optional hardware-accelerated gfxstream 3D backend
    let gfxstream: Option<Arc<GfxstreamBackend>> = match &config.gfxstream_lib_dir {
        Some(dir) => match GfxstreamBackend::load_and_init(
            dir,
            config.display_width,
            config.display_height,
            config.headless,
        ) {
            Ok(backend) => {
                log::info!("Initialized hardware gfxstream 3D backend from {:?}", dir);
                Some(Arc::new(backend))
            }
            Err(e) => {
                log::warn!("Falling back to 2D virtio-gpu (gfxstream init failed: {e})");
                None
            }
        },
        None => None,
    };

    let ioapic = Arc::new(IoApic::new());
    let virtio_irq: Arc<dyn VirtioIrqSender> = Arc::new(WhpxVirtioIrq {
        partition: Arc::clone(&partition),
        ioapic: Arc::clone(&ioapic),
        sink: WhpxIrqSink(Arc::clone(&partition)),
    });
    let virtio_mem: Arc<dyn VirtioMem> = Arc::clone(&mem_adapter) as Arc<dyn VirtioMem>;

    let mut pci = PciBus::new();
    let mut next_bar_addr: u32 = 0xD000_0000;
    let mut next_gsi: u8 = 5;

    for disk in &config.disks {
        let blk = VirtioBlk::open(&disk.path, disk.read_only, &disk.serial_id)
            .with_context(|| format!("Failed to open disk {:?}", disk.path))?;
        let dev = Arc::new(VirtioPciDevice::new(
            disk.pci_slot,
            next_bar_addr,
            next_gsi,
            Arc::clone(&virtio_mem),
            Arc::clone(&virtio_irq),
            Arc::new(blk),
        ));
        log::info!(
            "Attached virtio-blk '{}' ({}) at PCI 00:{:02x}.0 BAR0=0x{:08X} GSI={}",
            disk.serial_id,
            if disk.read_only { "ro" } else { "rw" },
            disk.pci_slot,
            next_bar_addr,
            next_gsi
        );
        pci.add_device(dev);
        next_bar_addr += 0x10000;
        next_gsi += 1;
    }

    // PCI 00:07.0: virtio-rng
    pci.add_device(Arc::new(VirtioPciDevice::new(
        7,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::new(VirtioRng::new()),
    )));
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:08.0: virtio-console (/dev/hvc0 - interactive Android console)
    let console0_backend = Arc::new(VirtioConsole::new());
    let console0_pci = Arc::new(VirtioPciDevice::new(
        8,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&console0_backend) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&console0_pci) as Arc<dyn devices::pci::PciDevice>);
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:09.0: virtio-gpu (Gfxstream 3D or 2D fallback)
    let fb = Arc::new(SharedFramebuffer::new(
        config.display_width,
        config.display_height,
    ));
    let gpu: Arc<VirtioGpu> = match &gfxstream {
        Some(gfx) => VirtioGpu::new_with_gfxstream(
            config.display_width,
            config.display_height,
            Arc::new(FbCallback(Arc::clone(&fb))),
            Arc::clone(gfx),
        ),
        None => Arc::new(VirtioGpu::new(
            config.display_width,
            config.display_height,
            Arc::new(FbCallback(Arc::clone(&fb))),
        )),
    };
    let gpu_pci = Arc::new(VirtioPciDevice::new(
        9,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&gpu) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&gpu_pci) as Arc<dyn devices::pci::PciDevice>);
    log::info!(
        "Attached virtio-gpu ({}x{}, {}) at PCI 00:09.0 BAR0=0x{:08X}",
        config.display_width,
        config.display_height,
        if gfxstream.is_some() { "gfxstream-3D" } else { "2D" },
        next_bar_addr
    );
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:0A.0: virtio-input (touchscreen)
    let touch_backend = Arc::new(VirtioInput::new_touchscreen());
    let touch_pci = Arc::new(VirtioPciDevice::new(
        10,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&touch_backend) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&touch_pci) as Arc<dyn devices::pci::PciDevice>);
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:0B.0: virtio-input (keyboard)
    let kbd_backend = Arc::new(VirtioInput::new_keyboard());
    let kbd_pci = Arc::new(VirtioPciDevice::new(
        11,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&kbd_backend) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&kbd_pci) as Arc<dyn devices::pci::PciDevice>);
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:0C.0: virtio-net (eth0 backed by pure-Rust smoltcp user-mode stack + ADB forwarder)
    let net_stack_cell = Arc::new(OnceLock::<UserNetStack>::new());
    let net_backend = Arc::new(VirtioNet::new(
        GUEST_MAC,
        Arc::new(NetTxForwarder(Arc::clone(&net_stack_cell))),
    ));
    let net_pci = Arc::new(VirtioPciDevice::new(
        12,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&net_backend) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&net_pci) as Arc<dyn devices::pci::PciDevice>);
    log::info!(
        "Attached virtio-net (MAC {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}) at PCI 00:0c.0 BAR0=0x{:08X}",
        GUEST_MAC[0], GUEST_MAC[1], GUEST_MAC[2], GUEST_MAC[3], GUEST_MAC[4], GUEST_MAC[5],
        next_bar_addr
    );
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:0D.0: Goldfish Address Space (0x607D:0xF153 rev 1) for Android Gralloc 3.0 shared RAM
    let as_area_ram = Arc::new(
        HostMemRegion::new(GOLDFISH_AS_DEFAULT_AREA_SIZE as usize)
            .context("Failed to allocate Goldfish Address Space BAR1 region")?,
    );
    unsafe {
        partition
            .map_gpa_range(
                as_area_ram.as_mut_ptr(),
                GOLDFISH_AS_DEFAULT_AREA_GPA,
                GOLDFISH_AS_DEFAULT_AREA_SIZE,
            )
            .context("Failed to map Goldfish Address Space BAR1 into WHPX")?;
    }
    let as_area_gpa = Arc::new(AtomicU64::new(GOLDFISH_AS_DEFAULT_AREA_GPA));
    mem_adapter.set_address_space_area(Arc::clone(&as_area_ram), Arc::clone(&as_area_gpa));
    let as_mem = Arc::new(WhpxAddressSpaceMem {
        partition: Arc::clone(&partition),
        guest_mem: Arc::clone(&memory),
        area_ram: as_area_ram,
        mapped_gpa: as_area_gpa,
    });
    let goldfish_as = Arc::new(GoldfishAddressSpace::new(
        13,
        next_bar_addr,
        GOLDFISH_AS_DEFAULT_AREA_GPA,
        GOLDFISH_AS_DEFAULT_AREA_SIZE,
        next_gsi,
        as_mem,
    ));
    pci.add_device(goldfish_as);
    log::info!(
        "Attached goldfish_address_space (512 MiB BAR1 @ 0x{:X}) at PCI 00:0d.0 BAR0=0x{:08X}",
        GOLDFISH_AS_DEFAULT_AREA_GPA,
        next_bar_addr
    );
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:0E.0: virtio-console multiport serial (/dev/vport<N>p0 -> /dev/bluetooth0) bridged to Windows WinRT BLE
    // Linux virtio_console numbers /dev/vport<N>p0 by global VirtIO device index:
    // disks.len() + rng(1) + console0(1) + gpu(1) + touch(1) + kbd(1) + net(1) = disks.len() + 6.
    let bt_vport = format!("/dev/vport{}p0", config.disks.len() + 6);
    let (bt_tx_sender, bt_tx_receiver) = std::sync::mpsc::channel::<Vec<u8>>();
    let bt_tx_sender = std::sync::Mutex::new(bt_tx_sender);
    let bt_console_backend = Arc::new(VirtioConsole::new_serial_port(
        "bluetooth",
        Arc::new(move |bytes| {
            if let Ok(tx) = bt_tx_sender.lock() {
                let _ = tx.send(bytes.to_vec());
            }
        }),
    ));
    let bt_console_pci = Arc::new(VirtioPciDevice::new(
        14,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&bt_console_backend) as Arc<dyn virtio::VirtioDevice>,
    ));
    {
        let con_rx = Arc::clone(&bt_console_backend);
        let pci_rx = Arc::clone(&bt_console_pci);
        let to_guest = Arc::new(move |h4_bytes: &[u8]| {
            con_rx.enqueue_rx(h4_bytes);
            pci_rx.inject_queue_work(0);
        });
        let ctrl = VirtualBleController::with_test_device(to_guest, config.bt_test_device);
        std::thread::Builder::new()
            .name("bt-hci-worker".into())
            .spawn(move || {
                while let Ok(bytes) = bt_tx_receiver.recv() {
                    ctrl.feed_from_guest(&bytes);
                }
            })
            .context("Failed to spawn bt-hci-worker thread")?;
    }
    pci.add_device(Arc::clone(&bt_console_pci) as Arc<dyn devices::pci::PciDevice>);
    log::info!(
        "Attached virtio-console Bluetooth HCI ({} -> WinRT BLE) at PCI 00:0e.0 BAR0=0x{:08X}",
        bt_vport,
        next_bar_addr
    );
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // Match standard Android phone DPI (~411dp smallest width: 420dpi at 1080px, 240dpi at 540px)
    let smallest_px = config.display_width.min(config.display_height);
    let lcd_density = if smallest_px >= 900 { 420 } else { 240 };
    let boot_properties = vec![
        format!("ro.sf.lcd_density={lcd_density}"),
        format!("qemu.sf.lcd_density={lcd_density}"),
        format!("qemu.vport.bluetooth={bt_vport}"),
        format!("vendor.qemu.vport.bluetooth={bt_vport}"),
    ];

    // PCI 00:0F.0: virtio-vsock (guest CID = 3, host port 5000) for Android 14+ qemu_pipe services
    // (qemud:boot-properties, qemud:sensors, QemuMiscPipe). Placed after PCI 00:0E.0 so bt_vport stays unchanged.
    let vsock_backend = Arc::new(VirtioVsock::new(boot_properties.clone()));
    let vsock_pci = Arc::new(VirtioPciDevice::new(
        15,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&vsock_backend) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&vsock_pci) as Arc<dyn devices::pci::PciDevice>);
    log::info!(
        "Attached virtio-vsock (guest CID 3 -> qemu_pipe:5000) at PCI 00:0f.0 BAR0=0x{:08X}",
        next_bar_addr
    );

    next_bar_addr += 0x10000;
    // The Goldfish pipe owns the GSI after vsock's
    next_gsi = GOLDFISH_PIPE_GSI.max(next_gsi) + 1;

    // PCI 00:10.0: /dev/hvc1. Android's log service writes there and restarts every few
    // seconds, for good, when it is missing.
    pci.add_device(Arc::new(VirtioPciDevice::new(
        16,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::new(VirtioConsole::discarding()),
    )));
    next_bar_addr += 0x10000;
    next_gsi += 1;

    // PCI 00:11.0: virtio-balloon, returns memory Android does not use to Windows
    let balloon_ram = Arc::clone(&memory);
    // What does not fit below the PCI window continues at 4 GiB
    let memory_end = (4u64 << 30) + ((config.ram_mb as u64) << 20);
    let balloon = Arc::new(VirtioBalloon::new(Arc::new(move |gpa, len| {
        if let Err(e) = balloon_ram.release(gpa, len) {
            log::warn!("Could not return guest memory: {e}");
        }
    }), memory_end));
    let balloon_pci = Arc::new(VirtioPciDevice::new(
        17,
        next_bar_addr,
        next_gsi,
        Arc::clone(&virtio_mem),
        Arc::clone(&virtio_irq),
        Arc::clone(&balloon) as Arc<dyn virtio::VirtioDevice>,
    ));
    pci.add_device(Arc::clone(&balloon_pci) as Arc<dyn devices::pci::PciDevice>);

    // Create all vCPUs (0 = BSP in 64-bit Long Mode, 1..N = APs in StartupSuspend waiting for SIPI)
    let mut vcpus = Vec::with_capacity(vcpu_count as usize);
    for vp_idx in 0..vcpu_count {
        let vcpu = WhpxVcpu::new(Arc::clone(&partition), vp_idx)?;
        if vp_idx == 0 {
            let reg_names = [
                WHvX64RegisterCr0,
                WHvX64RegisterCr3,
                WHvX64RegisterCr4,
                WHvX64RegisterEfer,
                WHvX64RegisterCs,
                WHvX64RegisterDs,
                WHvX64RegisterEs,
                WHvX64RegisterFs,
                WHvX64RegisterGs,
                WHvX64RegisterSs,
                WHvX64RegisterTr,
                WHvX64RegisterLdtr,
                WHvX64RegisterGdtr,
                WHvX64RegisterIdtr,
                WHvX64RegisterRip,
                WHvX64RegisterRsi,
                WHvX64RegisterRsp,
                WHvX64RegisterRflags,
            ];
            let reg_values = [
                reg64(0x8005_0033),
                reg64(boot_info.pml4_gpa),
                reg64(0x0000_0020),
                reg64(0x0000_0500),
                seg_reg(0, 0xFFFF_FFFF, 0x08, 0xA09B),
                seg_reg(0, 0xFFFF_FFFF, 0x10, 0xC093),
                seg_reg(0, 0xFFFF_FFFF, 0x10, 0xC093),
                seg_reg(0, 0xFFFF_FFFF, 0x10, 0xC093),
                seg_reg(0, 0xFFFF_FFFF, 0x10, 0xC093),
                seg_reg(0, 0xFFFF_FFFF, 0x10, 0xC093),
                seg_reg(0, 0x0000_FFFF, 0x18, 0x008B),
                seg_reg(0, 0x0000_0000, 0x00, 0x0082),
                table_reg(boot_info.gdt_gpa, boot_info.gdt_limit),
                table_reg(0, 0),
                reg64(boot_info.entry_rip),
                reg64(boot_info.zero_page_gpa),
                reg64(0x0000_6FF0),
                reg64(0x0000_0002),
            ];
            vcpu.set_registers(&reg_names, &reg_values)?;
        } else {
            // Put AP in wait-for-SIPI state; WHPX XAPIC wakes it automatically on BSP INIT+SIPI
            vcpu.set_registers(
                &[WHvRegisterInternalActivityState],
                &[internal_activity_reg(true)],
            )?;
        }
        vcpus.push(vcpu);
    }

    let goldfish_pipe = GoldfishPipe::new(
        Arc::clone(&mem_adapter) as Arc<dyn PipeGuestMem>,
        boot_properties,
    )
    .with_buffer_use_handler({
        let gpu = Arc::clone(&gpu);
        Box::new(move |handle, in_use| gpu.hold_color_buffer(handle, in_use))
    });
    log::info!(
        "Attached goldfish_pipe (ACPI GFSH0003) at MMIO 0x{:X} GSI={}",
        GOLDFISH_PIPE_MMIO_BASE,
        GOLDFISH_PIPE_GSI
    );

    let bus = Arc::new(DeviceBus::new(
        vcpu_count,
        Arc::clone(&partition),
        ioapic,
        pci,
        goldfish_pipe,
    ));
    let stop_flag = Arc::new(AtomicBool::new(false));

    // Async gfxstream fence completion dispatcher thread
    if gfxstream.is_some() {
        let gpu_c = Arc::clone(&gpu);
        let gpu_pci_c = Arc::clone(&gpu_pci);
        let stop_c = Arc::clone(&stop_flag);
        std::thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                if gpu_c.wait_for_completed_fences(std::time::Duration::from_secs(1)) {
                    gpu_pci_c.inject_queue_work(0);
                }
            }
        });
    }

    memory::start(balloon, balloon_pci, config.ram_mb as u64, Arc::clone(&stop_flag))
        .context("Failed to spawn memory-balloon thread")?;

    // Start pure-Rust smoltcp user-mode network stack (ARP, ICMP, DHCP, ADB port forwarding)
    {
        let net_b = Arc::clone(&net_backend);
        let net_p = Arc::clone(&net_pci);
        let send_to_guest: Arc<dyn Fn(Vec<u8>) + Send + Sync> = Arc::new(move |frame| {
            net_b.enqueue_rx_frame(frame);
            net_p.inject_queue_work(0);
        });
        let stack = UserNetStack::start(config.adb_port, send_to_guest, Arc::clone(&stop_flag));
        let _ = net_stack_cell.set(stack);
    }

    // Optional interactive host stdin -> Android /dev/hvc0 shell
    if config.interactive_console {
        let con_stdin = Arc::clone(&console0_backend);
        let con_pci_stdin = Arc::clone(&console0_pci);
        let stop_stdin = Arc::clone(&stop_flag);
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 64];
            while !stop_stdin.load(Ordering::Relaxed) {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        con_stdin.enqueue_rx(&buf[..n]);
                        con_pci_stdin.inject_queue_work(0);
                    }
                }
            }
        });
    }

    // PIT Channel 0 periodic IRQ 0 timer thread
    {
        let bus_pit = Arc::clone(&bus);
        let stop_pit = Arc::clone(&stop_flag);
        std::thread::spawn(move || {
            while !stop_pit.load(Ordering::Relaxed) {
                if bus_pit.platform.wait_pit_tick(std::time::Duration::from_secs(1)) {
                    bus_pit.raise_gsi(0);
                }
            }
        });
    }

    // Helper that configures guest eth0 + adbd:5555 over /dev/hvc0 when needed for ADB/APK install
    let bootstrap_guest_adb: Arc<dyn Fn() + Send + Sync> = {
        let con_adb = Arc::clone(&console0_backend);
        let con_pci_adb = Arc::clone(&console0_pci);
        Arc::new(move || {
            let payload = format!("\n{GUEST_ADB_NET_BOOTSTRAP_CMD}\n");
            con_adb.enqueue_rx(payload.as_bytes());
            con_pci_adb.inject_queue_work(0);
        })
    };

    let base_title = if gfxstream.is_some() {
        "Rust Android Emulator (WHPX + Gfxstream 3D)".to_string()
    } else {
        "Rust Android Emulator (WHPX)".to_string()
    };

    let apk_installer = ApkInstaller::start(
        config.adb_path.clone(),
        config.adb_port,
        base_title.clone(),
        Arc::clone(&fb),
        Arc::clone(&bootstrap_guest_adb),
        Arc::clone(&stop_flag),
    );

    // Quietly bring up guest eth0 + adbd after boot in normal GUI mode so drag-and-drop APK
    // installs and `adb connect` work instantaneously without manual shell setup.
    if !config.headless && !config.interactive_console && config.shell_cmd.is_none() {
        let stop_adb = Arc::clone(&stop_flag);
        let boot_adb = Arc::clone(&bootstrap_guest_adb);
        let adb_path = config.adb_path.clone();
        let adb_port = config.adb_port;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(18));
            if stop_adb.load(Ordering::Relaxed) {
                return;
            }
            match adb_path {
                Some(adb) => apk::bring_up_adb(&adb, adb_port, &boot_adb, &stop_adb),
                None => boot_adb(),
            }
        });

        // Watch Android's native `mCurrentRotation` and smoothly rotate the host window via
        // DirectComposition when landscape games rotate the phone to ROTATION_90 / ROTATION_270.
        orientation::start_rotation_watcher(
            config.adb_path.clone(),
            config.adb_port,
            Arc::clone(&fb),
            {
                let gpu = Arc::clone(&gpu);
                Arc::new(move || gpu.command_count())
            },
            Arc::clone(&stop_flag),
        );
    }

    if let Some(apk_path) = config.install_apk.clone() {
        let stop_apk = Arc::clone(&stop_flag);
        let installer_c = apk_installer.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(14));
            if !stop_apk.load(Ordering::Relaxed) {
                installer_c.enqueue(apk_path);
            }
        });
    }

    if let Some(cmd) = config.shell_cmd.clone() {
        let stop_cmd = Arc::clone(&stop_flag);
        let con_cmd = Arc::clone(&console0_backend);
        let con_pci_cmd = Arc::clone(&console0_pci);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(12));
            if stop_cmd.load(Ordering::Relaxed) {
                return;
            }
            let payload = format!("\n{cmd}\n");
            con_cmd.enqueue_rx(payload.as_bytes());
            con_pci_cmd.inject_queue_work(0);
        });
    }

    if let Some(secs) = config.max_seconds {
        let part_clone = Arc::clone(&partition);
        let stop_clone = Arc::clone(&stop_flag);
        let fb_clone = Arc::clone(&fb);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            stop_clone.store(true, Ordering::SeqCst);
            part_clone.cancel_all_vcpus();
            fb_clone.notify_shutdown();
        });
    }

    // Spawn worker threads for all vCPUs (0..vcpu_count)
    let mut vcpu_handles = Vec::with_capacity(vcpus.len());
    for mut vcpu in vcpus {
        let vp_idx = vcpu.vp_index();
        let bus_v = Arc::clone(&bus);
        let stop_v = Arc::clone(&stop_flag);
        let fb_v = Arc::clone(&fb);
        let part_v = Arc::clone(&partition);
        let handle = std::thread::Builder::new()
            .name(format!("vcpu-{vp_idx}"))
            .spawn(move || -> Result<()> {
                log::info!("Starting vCPU {vp_idx}...");
                loop {
                    if stop_v.load(Ordering::Relaxed) || bus_v.platform.shutdown_requested() {
                        if vp_idx == 0 {
                            log::info!("VM shutdown requested.");
                        }
                        break;
                    }
                    match vcpu.run_once(bus_v.as_ref())? {
                        VcpuStopReason::Continue => {}
                        VcpuStopReason::Halted => {
                            log::info!("vCPU {vp_idx} halted.");
                            break;
                        }
                        VcpuStopReason::Canceled => {
                            log::info!("vCPU {vp_idx} execution canceled.");
                            break;
                        }
                        VcpuStopReason::UnrecoverableException { rip } => {
                            bus_v.serial.flush();
                            stop_v.store(true, Ordering::SeqCst);
                            part_v.cancel_all_vcpus();
                            fb_v.notify_shutdown();
                            anyhow::bail!("vCPU {vp_idx} triple-faulted at RIP=0x{rip:016X}");
                        }
                    }
                }
                stop_v.store(true, Ordering::SeqCst);
                part_v.cancel_all_vcpus();
                fb_v.notify_shutdown();
                bus_v.serial.flush();
                Ok(())
            })?;
        vcpu_handles.push(handle);
    }

    if !config.headless {
        let input_cb: Arc<dyn Fn(HostInputEvent) + Send + Sync> = Arc::new(move |ev| match ev {
            HostInputEvent::Touch { x, y, down } => {
                let ax = (x * ABS_MAX as f32).round() as u32;
                let ay = (y * ABS_MAX as f32).round() as u32;
                touch_backend.push_events(&[
                    VirtioInputEvent {
                        type_: EV_ABS,
                        code: ABS_X,
                        value: ax,
                    },
                    VirtioInputEvent {
                        type_: EV_ABS,
                        code: ABS_Y,
                        value: ay,
                    },
                    VirtioInputEvent {
                        type_: EV_KEY,
                        code: BTN_TOUCH,
                        value: if down { 1 } else { 0 },
                    },
                    VirtioInputEvent {
                        type_: EV_SYN,
                        code: SYN_REPORT,
                        value: 0,
                    },
                ]);
                touch_pci.inject_queue_work(0);
            }
            HostInputEvent::Key {
                evdev_code,
                pressed,
            } => {
                kbd_backend.push_events(&[
                    VirtioInputEvent {
                        type_: EV_KEY,
                        code: evdev_code,
                        value: if pressed { 1 } else { 0 },
                    },
                    VirtioInputEvent {
                        type_: EV_SYN,
                        code: SYN_REPORT,
                        value: 0,
                    },
                ]);
                kbd_pci.inject_queue_work(0);
            }
        });

        // Start at native orientation (405x720 for 1080x1920 portrait phone) and smoothly
        // rotate to landscape (1024x576) whenever Android enters ROTATION_90 / ROTATION_270.
        let (win_w, win_h) = logical_window_size_for_rotation(
            config.display_width,
            config.display_height,
            DisplayRotation::Deg0,
        );
        let on_file_drop: display::FileDropCallback = {
            let installer = apk_installer.clone();
            Arc::new(move |path| installer.enqueue(path))
        };

        if let Some(ref gfx) = gfxstream {
            let gfx_win = Arc::clone(gfx);
            let on_surface = Arc::new(
                move |hwnd: *mut std::ffi::c_void, x: i32, y: i32, w: u32, h: u32| {
                    // Pass `(w, h)` as BOTH window size and `fb_w/fb_h`: libgfxstream_backend.dll
                    // sizes its OpenGL post viewport to `(fb_w, fb_h)`, so passing the guest's
                    // larger 1080x1920 resolution caused 2x zoom clipping inside a 506x900 window.
                    gfx_win.setup_window(hwnd, x, y, w as i32, h as i32, w as i32, h as i32);
                },
            );
            display::run_native_window(
                base_title,
                win_w,
                win_h,
                config.display_width,
                config.display_height,
                Arc::clone(&fb),
                on_surface,
                input_cb,
                on_file_drop,
                Arc::clone(&stop_flag),
            )?;
        } else {
            display::run_window(
                base_title,
                win_w,
                win_h,
                Arc::clone(&fb),
                input_cb,
                on_file_drop,
                Arc::clone(&stop_flag),
            )?;
        }
        stop_flag.store(true, Ordering::SeqCst);
        partition.cancel_all_vcpus();
    }

    let mut first_err: Option<anyhow::Error> = None;
    for h in vcpu_handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some(anyhow::anyhow!("vCPU thread panicked"));
                }
            }
        }
    }

    log::info!(
        "VM exited cleanly. Total virtio-gpu frames flushed: {}",
        gpu.flush_count()
    );
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(())
}
