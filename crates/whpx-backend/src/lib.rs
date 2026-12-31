use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use thiserror::Error;
use windows_sys::Win32::System::Hypervisor::{
    WHvCancelRunVirtualProcessor, WHvCapabilityCodeExtendedVmExits, WHvCapabilityCodeFeatures,
    WHvCapabilityCodeHypervisorPresent, WHvCapabilityCodeProcessorFeatures,
    WHvCapabilityCodeProcessorVendor, WHvCreatePartition, WHvCreateVirtualProcessor,
    WHvDeletePartition, WHvDeleteVirtualProcessor, WHvEmulatorCreateEmulator,
    WHvEmulatorDestroyEmulator, WHvEmulatorTryIoEmulation, WHvEmulatorTryMmioEmulation,
    WHvGetCapability, WHvGetVirtualProcessorRegisters, WHvMapGpaRange, WHvRequestInterrupt,
    WHvRunVirtualProcessor, WHvSetPartitionProperty, WHvSetVirtualProcessorRegisters,
    WHvSetupPartition, WHvTranslateGva, WHvUnmapGpaRange, WHvMapGpaRangeFlagExecute,
    WHvMapGpaRangeFlagRead, WHvMapGpaRangeFlagWrite, WHvMsrActionIgnoreWriteReadZero,
    WHvPartitionPropertyCodeExtendedVmExits, WHvPartitionPropertyCodeLocalApicEmulationMode,
    WHvPartitionPropertyCodeProcessorCount, WHvPartitionPropertyCodeUnimplementedMsrAction,
    WHvRunVpExitReasonCanceled, WHvRunVpExitReasonMemoryAccess, WHvRunVpExitReasonNone,
    WHvRunVpExitReasonUnrecoverableException, WHvRunVpExitReasonX64ApicEoi,
    WHvRunVpExitReasonX64Cpuid, WHvRunVpExitReasonX64Halt, WHvRunVpExitReasonX64IoPortAccess,
    WHvRunVpExitReasonX64MsrAccess, WHvTranslateGvaFlagNone,
    WHvX64LocalApicEmulationModeXApic, WHV_CAPABILITY, WHV_EMULATOR_CALLBACKS,
    WHV_EMULATOR_IO_ACCESS_INFO, WHV_EMULATOR_MEMORY_ACCESS_INFO, WHV_EMULATOR_STATUS,
    WHV_INTERRUPT_CONTROL, WHV_PARTITION_HANDLE, WHV_PARTITION_PROPERTY, WHV_REGISTER_NAME,
    WHV_REGISTER_VALUE, WHV_RUN_VP_EXIT_CONTEXT, WHV_TRANSLATE_GVA_FLAGS,
    WHV_TRANSLATE_GVA_RESULT, WHV_TRANSLATE_GVA_RESULT_CODE, WHV_X64_SEGMENT_REGISTER,
    WHV_X64_TABLE_REGISTER,
};
use windows_sys::Win32::System::Memory::{
    DiscardVirtualMemory, VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};

pub use windows_sys::Win32::System::Hypervisor::{
    WHvRegisterInternalActivityState, WHvX64RegisterApicId, WHvX64RegisterCr0, WHvX64RegisterCr2,
    WHvX64RegisterCr3, WHvX64RegisterCr4, WHvX64RegisterCs, WHvX64RegisterDs, WHvX64RegisterEfer,
    WHvX64RegisterEs, WHvX64RegisterFs, WHvX64RegisterGdtr, WHvX64RegisterGs, WHvX64RegisterIdtr,
    WHvX64RegisterLdtr, WHvX64RegisterR10, WHvX64RegisterR11, WHvX64RegisterR12, WHvX64RegisterR13,
    WHvX64RegisterR14, WHvX64RegisterR15, WHvX64RegisterR8, WHvX64RegisterR9, WHvX64RegisterRax,
    WHvX64RegisterRbp, WHvX64RegisterRbx, WHvX64RegisterRcx, WHvX64RegisterRdi, WHvX64RegisterRdx,
    WHvX64RegisterRflags, WHvX64RegisterRip, WHvX64RegisterRsi, WHvX64RegisterRsp,
    WHvX64RegisterSs, WHvX64RegisterTr,
};

const PAGE_SIZE: u64 = 4096;

/// 3 GiB boundary: below this is Low RAM, [3 GiB .. 4 GiB) is the MMIO/PCI/APIC hole.
pub const LOW_RAM_LIMIT: u64 = 0xC000_0000;
/// High RAM starts at 4 GiB when guest RAM exceeds 3 GiB.
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;

#[derive(Debug, Error)]
pub enum WhpxError {
    #[error("WHPX API call `{op}` failed with HRESULT 0x{hr:08X}")]
    ApiError { op: &'static str, hr: u32 },
    #[error("Windows Hypervisor Platform (WHPX) is not enabled or not present on this machine")]
    NotPresent,
    #[error("Failed to allocate {size} bytes of guest RAM")]
    AllocFailed { size: usize },
    #[error("Guest memory access out of bounds: gpa=0x{gpa:016X}, len={len}")]
    OutOfBounds { gpa: u64, len: usize },
    #[error("WHPX instruction emulation failed: status=0x{status:08X}")]
    EmulationFailed { status: u32 },
}

pub type Result<T> = std::result::Result<T, WhpxError>;

#[derive(Debug, Clone)]
pub struct WhpxCapabilities {
    pub hypervisor_present: bool,
    pub features: u64,
    pub extended_vm_exits: u64,
    pub processor_vendor: u32,
    pub processor_features: u64,
}

fn check_hr(op: &'static str, hr: i32) -> Result<()> {
    if hr < 0 {
        Err(WhpxError::ApiError { op, hr: hr as u32 })
    } else {
        Ok(())
    }
}

fn query_capability(code: i32) -> Result<WHV_CAPABILITY> {
    let mut cap: WHV_CAPABILITY = unsafe { zeroed() };
    let mut written: u32 = 0;
    let hr = unsafe {
        WHvGetCapability(
            code,
            (&mut cap as *mut WHV_CAPABILITY).cast(),
            size_of::<WHV_CAPABILITY>() as u32,
            &mut written,
        )
    };
    check_hr("WHvGetCapability", hr)?;
    Ok(cap)
}

/// Probe the host Windows Hypervisor Platform capabilities.
pub fn probe_capabilities() -> Result<WhpxCapabilities> {
    let present = query_capability(WHvCapabilityCodeHypervisorPresent)?;
    let hypervisor_present = unsafe { present.HypervisorPresent != 0 };
    if !hypervisor_present {
        return Ok(WhpxCapabilities {
            hypervisor_present: false,
            features: 0,
            extended_vm_exits: 0,
            processor_vendor: 0,
            processor_features: 0,
        });
    }

    let features = unsafe { query_capability(WHvCapabilityCodeFeatures)?.Features.AsUINT64 };
    let extended_vm_exits = unsafe {
        query_capability(WHvCapabilityCodeExtendedVmExits)?
            .ExtendedVmExits
            .AsUINT64
    };
    let processor_vendor =
        unsafe { query_capability(WHvCapabilityCodeProcessorVendor)?.ProcessorVendor as u32 };
    let processor_features = unsafe {
        query_capability(WHvCapabilityCodeProcessorFeatures)?
            .ProcessorFeatures
            .AsUINT64
    };

    Ok(WhpxCapabilities {
        hypervisor_present,
        features,
        extended_vm_exits,
        processor_vendor,
        processor_features,
    })
}

/// Contiguous host allocation representing guest physical RAM (split around 3..4 GiB MMIO hole if > 3 GiB).
pub struct GuestMemory {
    ptr: *mut u8,
    total_size: usize,
    low_size: u64,
    high_size: u64,
}

unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    pub fn new(total_size: usize) -> Result<Self> {
        // Round up to 4 KiB pages
        let total_size = (total_size + 0xFFF) & !0xFFF;
        let ptr = unsafe {
            VirtualAlloc(null(), total_size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        if ptr.is_null() {
            return Err(WhpxError::AllocFailed { size: total_size });
        }

        let total_u64 = total_size as u64;
        let (low_size, high_size) = if total_u64 <= LOW_RAM_LIMIT {
            (total_u64, 0)
        } else {
            (LOW_RAM_LIMIT, total_u64 - LOW_RAM_LIMIT)
        };

        Ok(Self {
            ptr,
            total_size,
            low_size,
            high_size,
        })
    }

    pub fn low_ram_size(&self) -> u64 {
        self.low_size
    }

    pub fn high_ram_size(&self) -> u64 {
        self.high_size
    }

    pub fn total_size(&self) -> usize {
        self.total_size
    }

    /// Translate a GPA into an offset inside our contiguous host buffer.
    fn gpa_to_host_offset(&self, gpa: u64, len: usize) -> Result<usize> {
        let end = gpa
            .checked_add(len as u64)
            .ok_or(WhpxError::OutOfBounds { gpa, len })?;
        if end <= self.low_size {
            Ok(gpa as usize)
        } else if self.high_size > 0
            && gpa >= HIGH_RAM_START
            && end <= HIGH_RAM_START + self.high_size
        {
            Ok((self.low_size + (gpa - HIGH_RAM_START)) as usize)
        } else {
            Err(WhpxError::OutOfBounds { gpa, len })
        }
    }

    pub fn write_slice(&self, gpa: u64, data: &[u8]) -> Result<()> {
        let off = self.gpa_to_host_offset(gpa, data.len())?;
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(off), data.len());
        }
        Ok(())
    }

    pub fn read_slice(&self, gpa: u64, buf: &mut [u8]) -> Result<()> {
        let off = self.gpa_to_host_offset(gpa, buf.len())?;
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.add(off), buf.as_mut_ptr(), buf.len());
        }
        Ok(())
    }

    pub fn write_u32(&self, gpa: u64, val: u32) -> Result<()> {
        self.write_slice(gpa, &val.to_le_bytes())
    }

    pub fn write_u64(&self, gpa: u64, val: u64) -> Result<()> {
        self.write_slice(gpa, &val.to_le_bytes())
    }

    pub fn read_u32(&self, gpa: u64) -> Result<u32> {
        let mut b = [0u8; 4];
        self.read_slice(gpa, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn read_u64(&self, gpa: u64) -> Result<u64> {
        let mut b = [0u8; 8];
        self.read_slice(gpa, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Zero-copy translation from GPA to host virtual pointer (for VirtIO-GPU gfxstream iovecs).
    pub fn gpa_to_host_ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let off = self.gpa_to_host_offset(gpa, len).ok()?;
        Some(unsafe { self.ptr.add(off) })
    }

    /// Hands whole pages the guest does not use back to Windows. They stay mapped and usable:
    /// their contents are undefined until written again. Returns the bytes handed back.
    pub fn release(&self, gpa: u64, len: u64) -> Result<u64> {
        let out_of_bounds = WhpxError::OutOfBounds { gpa, len: len as usize };
        let Some(end) = gpa.checked_add(len) else {
            return Err(out_of_bounds);
        };
        let Some(first) = gpa.checked_next_multiple_of(PAGE_SIZE) else {
            return Err(out_of_bounds);
        };
        let last = end & !(PAGE_SIZE - 1);
        if first >= last {
            return Ok(0);
        }
        let bytes = (last - first) as usize;
        let off = self.gpa_to_host_offset(first, bytes)?;
        // SAFETY: `gpa_to_host_offset` checked that the range lies inside our allocation, and
        // the guest declared the pages free, so losing their contents is fine.
        let status = unsafe { DiscardVirtualMemory(self.ptr.add(off).cast(), bytes) };
        if status != 0 {
            return Err(WhpxError::ApiError { op: "DiscardVirtualMemory", hr: status });
        }
        Ok(bytes as u64)
    }

    /// Raw host pointer for low RAM (gpa 0..low_size).
    pub fn low_host_ptr(&self) -> *mut c_void {
        self.ptr.cast()
    }

    /// Raw host pointer for high RAM (gpa 4GiB..4GiB+high_size).
    pub fn high_host_ptr(&self) -> *mut c_void {
        unsafe { self.ptr.add(self.low_size as usize).cast() }
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                VirtualFree(self.ptr.cast(), 0, MEM_RELEASE);
            }
        }
    }
}

/// Standalone page-aligned host RAM region (e.g. for Goldfish Address Space PCI BAR1).
/// Backed by Windows `VirtualAlloc` (demand-paged zero-initialized memory).
pub struct HostMemRegion {
    ptr: *mut u8,
    size: usize,
}

unsafe impl Send for HostMemRegion {}
unsafe impl Sync for HostMemRegion {}

impl HostMemRegion {
    pub fn new(size: usize) -> Result<Self> {
        let size = (size + 0xFFF) & !0xFFF;
        let ptr = unsafe {
            VirtualAlloc(null(), size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        if ptr.is_null() {
            return Err(WhpxError::AllocFailed { size });
        }
        Ok(Self { ptr, size })
    }

    pub fn as_mut_ptr(&self) -> *mut c_void {
        self.ptr.cast()
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn zero_range(&self, offset: usize, len: usize) {
        if let Some(end) = offset.checked_add(len) {
            if end <= self.size {
                unsafe {
                    std::ptr::write_bytes(self.ptr.add(offset), 0, len);
                }
            }
        }
    }

    pub fn read_range(&self, offset: usize, dst: &mut [u8]) -> bool {
        if let Some(end) = offset.checked_add(dst.len()) {
            if end <= self.size {
                unsafe {
                    std::ptr::copy_nonoverlapping(self.ptr.add(offset), dst.as_mut_ptr(), dst.len());
                }
                return true;
            }
        }
        false
    }

    pub fn write_range(&self, offset: usize, src: &[u8]) -> bool {
        if let Some(end) = offset.checked_add(src.len()) {
            if end <= self.size {
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.add(offset), src.len());
                }
                return true;
            }
        }
        false
    }

    pub fn ptr_at(&self, offset: usize, len: usize) -> Option<*mut u8> {
        let end = offset.checked_add(len)?;
        if end <= self.size {
            Some(unsafe { self.ptr.add(offset) })
        } else {
            None
        }
    }
}

impl Drop for HostMemRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                VirtualFree(self.ptr.cast(), 0, MEM_RELEASE);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TriggerMode {
    Edge,
    Level,
}

#[derive(Debug, Clone, Copy)]
pub struct CpuidResult {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// Callbacks implemented by the VMM to service device I/O and CPU exits.
pub trait VmExitHandler {
    fn io_read(&self, port: u16, size: u16) -> u32;
    fn io_write(&self, port: u16, size: u16, data: u32);
    fn mmio_read(&self, gpa: u64, data: &mut [u8]);
    fn mmio_write(&self, gpa: u64, data: &[u8]);
    fn cpuid(
        &self,
        vp_index: u32,
        leaf: u32,
        subleaf: u32,
        default: CpuidResult,
    ) -> CpuidResult;
    fn msr_read(&self, msr: u32) -> u64;
    fn msr_write(&self, msr: u32, val: u64);
    fn apic_eoi(&self, vector: u32);
}

/// Owned WHPX Partition handle with mapped guest memory.
pub struct WhpxPartition {
    handle: WHV_PARTITION_HANDLE,
    vcpu_count: u32,
    memory: Arc<GuestMemory>,
}

unsafe impl Send for WhpxPartition {}
unsafe impl Sync for WhpxPartition {}

impl WhpxPartition {
    pub fn new(vcpu_count: u32, memory: Arc<GuestMemory>) -> Result<Self> {
        let caps = probe_capabilities()?;
        if !caps.hypervisor_present {
            return Err(WhpxError::NotPresent);
        }

        let mut handle: WHV_PARTITION_HANDLE = 0;
        let hr = unsafe { WHvCreatePartition(&mut handle) };
        check_hr("WHvCreatePartition", hr)?;

        // Configure processor count
        let mut prop: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
        prop.ProcessorCount = vcpu_count;
        set_partition_prop(handle, WHvPartitionPropertyCodeProcessorCount, &prop)?;

        // Enable built-in XAPIC emulation
        let mut prop: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
        prop.LocalApicEmulationMode = WHvX64LocalApicEmulationModeXApic;
        set_partition_prop(handle, WHvPartitionPropertyCodeLocalApicEmulationMode, &prop)?;

        // Ignore unimplemented MSR writes and read 0 instead of injecting #GP
        let mut prop: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
        prop.UnimplementedMsrAction = WHvMsrActionIgnoreWriteReadZero;
        if let Err(e) = set_partition_prop(
            handle,
            WHvPartitionPropertyCodeUnimplementedMsrAction,
            &prop,
        ) {
            log::warn!("Could not set UnimplementedMsrAction (older Windows build?): {e}");
        }

        // Enable extended VM exits for CPUID (bit 0) and MSR (bit 1)
        let mut prop: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
        prop.ExtendedVmExits.AsUINT64 = 0x1 | 0x2;
        set_partition_prop(handle, WHvPartitionPropertyCodeExtendedVmExits, &prop)?;

        // Finalize partition setup
        let hr = unsafe { WHvSetupPartition(handle) };
        if hr < 0 {
            unsafe { WHvDeletePartition(handle) };
            return Err(WhpxError::ApiError {
                op: "WHvSetupPartition",
                hr: hr as u32,
            });
        }

        // Map Low RAM
        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        let hr = unsafe {
            WHvMapGpaRange(
                handle,
                memory.low_host_ptr(),
                0,
                memory.low_ram_size(),
                flags,
            )
        };
        if hr < 0 {
            unsafe { WHvDeletePartition(handle) };
            return Err(WhpxError::ApiError {
                op: "WHvMapGpaRange(low)",
                hr: hr as u32,
            });
        }

        // Map High RAM if > 3 GiB
        if memory.high_ram_size() > 0 {
            let hr = unsafe {
                WHvMapGpaRange(
                    handle,
                    memory.high_host_ptr(),
                    HIGH_RAM_START,
                    memory.high_ram_size(),
                    flags,
                )
            };
            if hr < 0 {
                unsafe {
                    WHvUnmapGpaRange(handle, 0, memory.low_ram_size());
                    WHvDeletePartition(handle);
                }
                return Err(WhpxError::ApiError {
                    op: "WHvMapGpaRange(high)",
                    hr: hr as u32,
                });
            }
        }

        Ok(Self {
            handle,
            vcpu_count,
            memory,
        })
    }

    pub fn handle(&self) -> WHV_PARTITION_HANDLE {
        self.handle
    }

    pub fn vcpu_count(&self) -> u32 {
        self.vcpu_count
    }

    pub fn memory(&self) -> &Arc<GuestMemory> {
        &self.memory
    }

    /// Map an additional host RAM region (e.g. PCI BAR1 shared memory) into guest physical memory.
    ///
    /// # Safety
    /// `host_ptr` must remain valid and allocated for at least `size` bytes until unmapped or the partition drops.
    pub unsafe fn map_gpa_range(&self, host_ptr: *mut c_void, gpa: u64, size: u64) -> Result<()> {
        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite;
        let hr = unsafe { WHvMapGpaRange(self.handle, host_ptr, gpa, size, flags) };
        check_hr("WHvMapGpaRange(extra)", hr)
    }

    /// Unmap a previously mapped GPA range.
    pub fn unmap_gpa_range(&self, gpa: u64, size: u64) -> Result<()> {
        let hr = unsafe { WHvUnmapGpaRange(self.handle, gpa, size) };
        check_hr("WHvUnmapGpaRange(extra)", hr)
    }

    /// Inject an interrupt into the guest LAPIC respecting delivery, destination, and trigger modes.
    pub fn request_interrupt(
        &self,
        destination: u32,
        vector: u8,
        delivery_mode: u8,
        dest_logical: bool,
        trigger: TriggerMode,
    ) -> Result<()> {
        let dest_mode_bit: u64 = if dest_logical { 1 } else { 0 };
        let trigger_bit: u64 = match trigger {
            TriggerMode::Edge => 0,
            TriggerMode::Level => 1,
        };
        // Type (bits 0..7), DestinationMode (bits 8..11), TriggerMode (bits 12..15)
        let ctrl = WHV_INTERRUPT_CONTROL {
            _bitfield: (delivery_mode as u64 & 0xFF)
                | (dest_mode_bit << 8)
                | (trigger_bit << 12),
            Destination: destination,
            Vector: vector as u32,
        };
        let hr = unsafe {
            WHvRequestInterrupt(
                self.handle,
                &ctrl,
                size_of::<WHV_INTERRUPT_CONTROL>() as u32,
            )
        };
        check_hr("WHvRequestInterrupt", hr)
    }

    /// Wake/cancel a running vCPU thread (for shutdown).
    pub fn cancel_vcpu(&self, vp_index: u32) -> Result<()> {
        let hr = unsafe { WHvCancelRunVirtualProcessor(self.handle, vp_index, 0) };
        check_hr("WHvCancelRunVirtualProcessor", hr)
    }

    /// Cancel all vCPUs in this partition.
    pub fn cancel_all_vcpus(&self) {
        for i in 0..self.vcpu_count {
            let _ = self.cancel_vcpu(i);
        }
    }
}

impl Drop for WhpxPartition {
    fn drop(&mut self) {
        unsafe {
            let _ = WHvUnmapGpaRange(self.handle, 0, self.memory.low_ram_size());
            if self.memory.high_ram_size() > 0 {
                let _ = WHvUnmapGpaRange(self.handle, HIGH_RAM_START, self.memory.high_ram_size());
            }
            let _ = WHvDeletePartition(self.handle);
        }
    }
}

fn set_partition_prop(
    handle: WHV_PARTITION_HANDLE,
    code: i32,
    prop: &WHV_PARTITION_PROPERTY,
) -> Result<()> {
    let hr = unsafe {
        WHvSetPartitionProperty(
            handle,
            code,
            (prop as *const WHV_PARTITION_PROPERTY).cast(),
            size_of::<WHV_PARTITION_PROPERTY>() as u32,
        )
    };
    check_hr("WHvSetPartitionProperty", hr)
}

/// Helper constructors for WHV register values.
pub fn reg64(val: u64) -> WHV_REGISTER_VALUE {
    WHV_REGISTER_VALUE { Reg64: val }
}

pub fn seg_reg(base: u64, limit: u32, selector: u16, attributes: u16) -> WHV_REGISTER_VALUE {
    let mut reg: WHV_REGISTER_VALUE = unsafe { zeroed() };
    reg.Segment = WHV_X64_SEGMENT_REGISTER {
        Base: base,
        Limit: limit,
        Selector: selector,
        Anonymous: windows_sys::Win32::System::Hypervisor::WHV_X64_SEGMENT_REGISTER_0 {
            Attributes: attributes,
        },
    };
    reg
}

pub fn table_reg(base: u64, limit: u16) -> WHV_REGISTER_VALUE {
    let mut reg: WHV_REGISTER_VALUE = unsafe { zeroed() };
    reg.Table = WHV_X64_TABLE_REGISTER {
        Pad: [0; 3],
        Limit: limit,
        Base: base,
    };
    reg
}

pub fn internal_activity_reg(startup_suspend: bool) -> WHV_REGISTER_VALUE {
    let mut reg: WHV_REGISTER_VALUE = unsafe { zeroed() };
    reg.InternalActivity.AsUINT64 = if startup_suspend { 1 } else { 0 };
    reg
}

/// Context passed into WinHvEmulation callbacks during one PIO/MMIO exit.
struct EmuCallContext<'a> {
    partition: WHV_PARTITION_HANDLE,
    vp_index: u32,
    handler: &'a dyn VmExitHandler,
}

unsafe extern "system" fn emu_io_port_cb(
    context: *const c_void,
    io_access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    let access = unsafe { &mut *io_access };
    if access.Direction == 0 {
        // Read (IN)
        access.Data = ctx.handler.io_read(access.Port, access.AccessSize);
    } else {
        // Write (OUT)
        ctx.handler
            .io_write(access.Port, access.AccessSize, access.Data);
    }
    0 // S_OK
}

unsafe extern "system" fn emu_memory_cb(
    context: *const c_void,
    mem_access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    let access = unsafe { &mut *mem_access };
    let size = (access.AccessSize as usize).min(8);
    if access.Direction == 0 {
        // Read
        ctx.handler
            .mmio_read(access.GpaAddress, &mut access.Data[..size]);
    } else {
        // Write
        ctx.handler
            .mmio_write(access.GpaAddress, &access.Data[..size]);
    }
    0 // S_OK
}

unsafe extern "system" fn emu_get_regs_cb(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    unsafe { WHvGetVirtualProcessorRegisters(ctx.partition, ctx.vp_index, names, count, values) }
}

unsafe extern "system" fn emu_set_regs_cb(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    unsafe { WHvSetVirtualProcessorRegisters(ctx.partition, ctx.vp_index, names, count, values) }
}

unsafe extern "system" fn emu_translate_gva_cb(
    context: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result_code: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> i32 {
    let ctx = unsafe { &*(context as *const EmuCallContext<'_>) };
    let mut res: WHV_TRANSLATE_GVA_RESULT = unsafe { zeroed() };
    let hr = unsafe {
        WHvTranslateGva(
            ctx.partition,
            ctx.vp_index,
            gva,
            flags | WHvTranslateGvaFlagNone,
            &mut res,
            gpa,
        )
    };
    if hr >= 0 {
        unsafe { *result_code = res.ResultCode };
    }
    hr
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuStopReason {
    Continue,
    Halted,
    Canceled,
    UnrecoverableException { rip: u64 },
}

/// A single WHPX Virtual Processor + WinHvEmulation instruction emulator.
pub struct WhpxVcpu {
    partition: Arc<WhpxPartition>,
    vp_index: u32,
    emulator: *mut c_void,
}

unsafe impl Send for WhpxVcpu {}

impl WhpxVcpu {
    pub fn new(partition: Arc<WhpxPartition>, vp_index: u32) -> Result<Self> {
        let hr = unsafe { WHvCreateVirtualProcessor(partition.handle(), vp_index, 0) };
        check_hr("WHvCreateVirtualProcessor", hr)?;

        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(emu_io_port_cb),
            WHvEmulatorMemoryCallback: Some(emu_memory_cb),
            WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_regs_cb),
            WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_regs_cb),
            WHvEmulatorTranslateGvaPage: Some(emu_translate_gva_cb),
        };
        let mut emulator: *mut c_void = null_mut();
        let hr = unsafe { WHvEmulatorCreateEmulator(&callbacks, &mut emulator) };
        if hr < 0 {
            unsafe { WHvDeleteVirtualProcessor(partition.handle(), vp_index) };
            return Err(WhpxError::ApiError {
                op: "WHvEmulatorCreateEmulator",
                hr: hr as u32,
            });
        }

        Ok(Self {
            partition,
            vp_index,
            emulator,
        })
    }

    pub fn vp_index(&self) -> u32 {
        self.vp_index
    }

    pub fn set_registers(
        &self,
        names: &[WHV_REGISTER_NAME],
        values: &[WHV_REGISTER_VALUE],
    ) -> Result<()> {
        assert_eq!(names.len(), values.len());
        let hr = unsafe {
            WHvSetVirtualProcessorRegisters(
                self.partition.handle(),
                self.vp_index,
                names.as_ptr(),
                names.len() as u32,
                values.as_ptr(),
            )
        };
        check_hr("WHvSetVirtualProcessorRegisters", hr)
    }

    pub fn get_registers(&self, names: &[WHV_REGISTER_NAME]) -> Result<Vec<WHV_REGISTER_VALUE>> {
        let mut values = vec![unsafe { zeroed::<WHV_REGISTER_VALUE>() }; names.len()];
        let hr = unsafe {
            WHvGetVirtualProcessorRegisters(
                self.partition.handle(),
                self.vp_index,
                names.as_ptr(),
                names.len() as u32,
                values.as_mut_ptr(),
            )
        };
        check_hr("WHvGetVirtualProcessorRegisters", hr)?;
        Ok(values)
    }

    /// Execute one WHvRunVirtualProcessor step and dispatch the VM exit to `handler`.
    pub fn run_once(&mut self, handler: &dyn VmExitHandler) -> Result<VcpuStopReason> {
        let mut exit: WHV_RUN_VP_EXIT_CONTEXT = unsafe { zeroed() };
        let hr = unsafe {
            WHvRunVirtualProcessor(
                self.partition.handle(),
                self.vp_index,
                (&mut exit as *mut WHV_RUN_VP_EXIT_CONTEXT).cast(),
                size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        };
        check_hr("WHvRunVirtualProcessor", hr)?;

        #[allow(non_upper_case_globals)]
        match exit.ExitReason {
            WHvRunVpExitReasonNone => Ok(VcpuStopReason::Continue),
            WHvRunVpExitReasonCanceled => Ok(VcpuStopReason::Canceled),
            WHvRunVpExitReasonX64Halt => Ok(VcpuStopReason::Halted),

            WHvRunVpExitReasonX64IoPortAccess => {
                let call_ctx = EmuCallContext {
                    partition: self.partition.handle(),
                    vp_index: self.vp_index,
                    handler,
                };
                let mut status: WHV_EMULATOR_STATUS = unsafe { zeroed() };
                let hr = unsafe {
                    WHvEmulatorTryIoEmulation(
                        self.emulator,
                        (&call_ctx as *const EmuCallContext<'_>).cast(),
                        &exit.VpContext,
                        &exit.Anonymous.IoPortAccess,
                        &mut status,
                    )
                };
                check_hr("WHvEmulatorTryIoEmulation", hr)?;
                let status_bits = unsafe { status.AsUINT32 };
                if (status_bits & 1) == 0 {
                    return Err(WhpxError::EmulationFailed {
                        status: status_bits,
                    });
                }
                Ok(VcpuStopReason::Continue)
            }

            WHvRunVpExitReasonMemoryAccess => {
                let call_ctx = EmuCallContext {
                    partition: self.partition.handle(),
                    vp_index: self.vp_index,
                    handler,
                };
                let mut status: WHV_EMULATOR_STATUS = unsafe { zeroed() };
                let hr = unsafe {
                    WHvEmulatorTryMmioEmulation(
                        self.emulator,
                        (&call_ctx as *const EmuCallContext<'_>).cast(),
                        &exit.VpContext,
                        &exit.Anonymous.MemoryAccess,
                        &mut status,
                    )
                };
                check_hr("WHvEmulatorTryMmioEmulation", hr)?;
                let status_bits = unsafe { status.AsUINT32 };
                if (status_bits & 1) == 0 {
                    let gpa = unsafe { exit.Anonymous.MemoryAccess.Gpa };
                    log::error!(
                        "MMIO emulation failed at RIP=0x{:016X} GPA=0x{:016X} status=0x{:08X}",
                        exit.VpContext.Rip,
                        gpa,
                        status_bits
                    );
                    return Err(WhpxError::EmulationFailed {
                        status: status_bits,
                    });
                }
                Ok(VcpuStopReason::Continue)
            }

            WHvRunVpExitReasonX64Cpuid => {
                let cpuid_ctx = unsafe { exit.Anonymous.CpuidAccess };
                let default = CpuidResult {
                    eax: cpuid_ctx.DefaultResultRax as u32,
                    ebx: cpuid_ctx.DefaultResultRbx as u32,
                    ecx: cpuid_ctx.DefaultResultRcx as u32,
                    edx: cpuid_ctx.DefaultResultRdx as u32,
                };
                let res = handler.cpuid(
                    self.vp_index,
                    cpuid_ctx.Rax as u32,
                    cpuid_ctx.Rcx as u32,
                    default,
                );
                let instr_len = (exit.VpContext._bitfield & 0x0F) as u64;
                let next_rip = exit.VpContext.Rip + if instr_len > 0 { instr_len } else { 2 };
                self.set_registers(
                    &[
                        WHvX64RegisterRip,
                        WHvX64RegisterRax,
                        WHvX64RegisterRbx,
                        WHvX64RegisterRcx,
                        WHvX64RegisterRdx,
                    ],
                    &[
                        reg64(next_rip),
                        reg64(res.eax as u64),
                        reg64(res.ebx as u64),
                        reg64(res.ecx as u64),
                        reg64(res.edx as u64),
                    ],
                )?;
                Ok(VcpuStopReason::Continue)
            }

            WHvRunVpExitReasonX64MsrAccess => {
                let msr_ctx = unsafe { exit.Anonymous.MsrAccess };
                let is_write = unsafe { (msr_ctx.AccessInfo.AsUINT32 & 1) != 0 };
                let instr_len = (exit.VpContext._bitfield & 0x0F) as u64;
                let next_rip = exit.VpContext.Rip + if instr_len > 0 { instr_len } else { 2 };

                if is_write {
                    let val = (msr_ctx.Rdx << 32) | (msr_ctx.Rax & 0xFFFF_FFFF);
                    handler.msr_write(msr_ctx.MsrNumber, val);
                    self.set_registers(&[WHvX64RegisterRip], &[reg64(next_rip)])?;
                } else {
                    let val = handler.msr_read(msr_ctx.MsrNumber);
                    self.set_registers(
                        &[WHvX64RegisterRip, WHvX64RegisterRax, WHvX64RegisterRdx],
                        &[
                            reg64(next_rip),
                            reg64(val & 0xFFFF_FFFF),
                            reg64(val >> 32),
                        ],
                    )?;
                }
                Ok(VcpuStopReason::Continue)
            }

            WHvRunVpExitReasonX64ApicEoi => {
                let vec = unsafe { exit.Anonymous.ApicEoi.InterruptVector };
                handler.apic_eoi(vec);
                Ok(VcpuStopReason::Continue)
            }

            WHvRunVpExitReasonUnrecoverableException => {
                log::error!(
                    "Unrecoverable exception (triple fault) at RIP=0x{:016X} CS=0x{:04X}",
                    exit.VpContext.Rip,
                    exit.VpContext.Cs.Selector
                );
                Ok(VcpuStopReason::UnrecoverableException {
                    rip: exit.VpContext.Rip,
                })
            }

            other => {
                log::warn!(
                    "Unhandled WHPX VM exit reason={} at RIP=0x{:016X}",
                    other,
                    exit.VpContext.Rip
                );
                Ok(VcpuStopReason::Continue)
            }
        }
    }
}

impl Drop for WhpxVcpu {
    fn drop(&mut self) {
        unsafe {
            if !self.emulator.is_null() {
                let _ = WHvEmulatorDestroyEmulator(self.emulator);
            }
            let _ = WHvDeleteVirtualProcessor(self.partition.handle(), self.vp_index);
        }
    }
}
