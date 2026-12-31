pub mod goldfish_as;
pub mod goldfish_pipe;
pub mod ioapic;
pub mod pci;
pub mod platform;
pub mod serial;

pub use goldfish_as::{
    AddressSpaceMemory, GoldfishAddressSpace, GOLDFISH_AS_DEFAULT_AREA_GPA,
    GOLDFISH_AS_DEFAULT_AREA_SIZE,
};
pub use goldfish_pipe::{
    GoldfishPipe, PipeGuestMem, GOLDFISH_PIPE_GSI, GOLDFISH_PIPE_MMIO_BASE,
    GOLDFISH_PIPE_MMIO_SIZE,
};
pub use ioapic::{IoApic, IrqSink};
pub use pci::PciBus;
pub use platform::PlatformDevices;
pub use serial::Serial16550;
