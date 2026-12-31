//! Checks that memory handed back to Windows leaves the process and that a running guest
//! never sees stale data afterwards. Needs the Windows Hypervisor Platform.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use whpx_backend::*;
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const MIB: usize = 1024 * 1024;
const BLOCK: u64 = 32 * MIB as u64;
const BLOCK_LEN: usize = 32 * MIB;

#[derive(Default)]
struct Port(AtomicU32);

impl VmExitHandler for Port {
    fn io_read(&self, _: u16, _: u16) -> u32 {
        0
    }
    fn io_write(&self, _: u16, _: u16, data: u32) {
        self.0.store(0x100 | (data & 0xFF), Ordering::SeqCst);
    }
    fn mmio_read(&self, _: u64, data: &mut [u8]) {
        data.fill(0xEE);
    }
    fn mmio_write(&self, _: u64, _: &[u8]) {}
    fn cpuid(&self, _: u32, _: u32, _: u32, default: CpuidResult) -> CpuidResult {
        default
    }
    fn msr_read(&self, _: u32) -> u64 {
        0
    }
    fn msr_write(&self, _: u32, _: u64) {}
    fn apic_eoi(&self, _: u32) {}
}

fn working_set_mib() -> usize {
    let mut info: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size) };
    info.WorkingSetSize / MIB
}

/// Real-mode guest: `mov al,[0]; out 0x10,al` with DS pointing into the released block.
fn guest_reads(vcpu: &mut WhpxVcpu, address: u64) -> u8 {
    let port = Port::default();
    vcpu.set_registers(
        &[WHvX64RegisterCs, WHvX64RegisterDs, WHvX64RegisterRip],
        &[
            seg_reg(0, 0xFFFF, 0, 0x009B),
            seg_reg(address, 0xFFFF, 0, 0x0093),
            reg64(0x1000),
        ],
    )
    .expect("registers");
    for _ in 0..16 {
        vcpu.run_once(&port).expect("run");
        let seen = port.0.load(Ordering::SeqCst);
        if seen != 0 {
            return seen as u8;
        }
    }
    panic!("guest never reported a value");
}

#[test]
fn released_memory_leaves_the_process_and_stays_usable() {
    let memory = Arc::new(GuestMemory::new(64 * MIB).expect("memory"));
    let partition = Arc::new(WhpxPartition::new(1, Arc::clone(&memory)).expect("partition"));
    let mut vcpu = WhpxVcpu::new(Arc::clone(&partition), 0).expect("vcpu");
    memory.write_slice(0x1000, &[0xA0, 0, 0, 0xE6, 0x10]).expect("code");
    memory.write_slice(BLOCK, &vec![0xAA; BLOCK_LEN]).expect("fill");
    let probe = BLOCK + 5 * MIB as u64;
    assert_eq!(guest_reads(&mut vcpu, probe), 0xAA);
    let before = working_set_mib();

    assert_eq!(memory.release(BLOCK, BLOCK_LEN as u64).expect("release"), BLOCK_LEN as u64);

    assert!(before - working_set_mib() >= 30, "memory stayed in the process");
    // Guest and host must see the same new page, not a stale one.
    memory.write_slice(probe, &[0x55]).expect("write");
    assert_eq!(guest_reads(&mut vcpu, probe), 0x55);
}

#[test]
fn only_whole_pages_inside_the_guest_are_released() {
    let memory = GuestMemory::new(MIB).expect("memory");
    memory.write_slice(0, &[7; 0x3000]).expect("fill");
    assert_eq!(memory.release(0x800, 0x1000).expect("no whole page"), 0);
    assert_eq!(memory.release(0x800, 0x2000).expect("one page"), 0x1000);
    let mut edge = [0u8; 1];
    for kept in [0xFFF, 0x2000] {
        memory.read_slice(kept, &mut edge).expect("read");
        assert_eq!(edge, [7]);
    }
    assert!(memory.release(0, 2 * MIB as u64).is_err());
    assert!(memory.release(u64::MAX - 4096, 8192).is_err());
}
