use crate::gfxstream::{
    GfxstreamBackend, IoVec, StreamRendererBox, StreamRendererResourceCreateArgs,
};
use std::collections::HashMap;

/// Far above the small numbers the guest kernel hands out from 1 upwards.
const CONTEXT_ID: u32 = 0x7FFF_FF01;
const RESOURCE_ID: u32 = 0x7FFF_FF01;
const CAPSET_GLES: u32 = 8;
const PIPE_WIDTH: u32 = 8192;
const FORMAT_R8_UNORM: u32 = 64;
const BIND_CUSTOM: u32 = 1 << 17;
const OP_RC_CLOSE_COLOR_BUFFER: u32 = 10014;
const OP_RC_OPEN_COLOR_BUFFER2: u32 = 10025;

/// The emulator's own command stream into the graphics library, next to those of the guest's
/// apps. It holds a reference to each graphics buffer for as long as Android has it open.
pub struct HostStream {
    open: bool,
    /// Transfers pass through here; the library keeps its address while the stream exists.
    backing: Box<[u8]>,
    /// Describes `backing`; kept because the library may hold on to it.
    iov: Box<[IoVec]>,
    /// References taken per buffer, so that none is dropped that was never taken.
    held: HashMap<u32, u32>,
}

impl HostStream {
    pub fn open(gfx: &GfxstreamBackend) -> Self {
        let created = gfx.context_create(CONTEXT_ID, b"emulator", CAPSET_GLES) == 0
            && gfx.resource_create(StreamRendererResourceCreateArgs {
                handle: RESOURCE_ID,
                target: 0,
                format: FORMAT_R8_UNORM,
                bind: BIND_CUSTOM,
                width: PIPE_WIDTH,
                height: 1,
                depth: 1,
                array_size: 1,
                ..Default::default()
            }) == 0;
        let mut backing: Box<[u8]> = vec![0; PIPE_WIDTH as usize].into();
        let iov = [IoVec { iov_base: backing.as_mut_ptr().cast(), iov_len: backing.len() }];
        let mut stream = Self { open: created, backing, iov: iov.into(), held: HashMap::new() };
        if created {
            gfx.resource_attach_iov(RESOURCE_ID, &mut stream.iov);
            gfx.ctx_attach_resource(CONTEXT_ID, RESOURCE_ID);
            // Service name, then the stream's leading 4-byte flags word.
            stream.send(gfx, b"pipe:opengles\0");
            stream.send(gfx, &0u32.to_le_bytes());
        }
        if !stream.open {
            log::warn!("No graphics command stream: buffers may vanish while in use");
        }
        stream
    }

    /// Returns once the reference is taken, so a close from the guest cannot overtake it.
    pub fn open_color_buffer(&mut self, gfx: &GfxstreamBackend, handle: u32) {
        self.send(gfx, &packet(OP_RC_OPEN_COLOR_BUFFER2, handle));
        if !self.open {
            return;
        }
        let reply = StreamRendererBox { w: 4, h: 1, d: 1, ..Default::default() };
        let rc = gfx.transfer_read_iov(RESOURCE_ID, CONTEXT_ID, 0, 0, 0, reply, 0);
        if rc != 0 || self.backing[..4] != [0; 4] {
            log::warn!("Could not hold graphics buffer {handle} ({rc}, {:?})", &self.backing[..4]);
            return;
        }
        *self.held.entry(handle).or_default() += 1;
    }

    pub fn close_color_buffer(&mut self, gfx: &GfxstreamBackend, handle: u32) {
        let Some(count) = self.held.get_mut(&handle) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.held.remove(&handle);
        }
        self.send(gfx, &packet(OP_RC_CLOSE_COLOR_BUFFER, handle));
    }

    fn send(&mut self, gfx: &GfxstreamBackend, bytes: &[u8]) {
        if !self.open {
            return;
        }
        let rc = gfx.transfer_write_iov_with_slice(RESOURCE_ID, CONTEXT_ID, 0, bytes);
        if rc != 0 {
            log::warn!("Graphics command stream failed ({rc}); buffers will not be freed");
            self.open = false;
        }
    }
}

fn packet(opcode: u32, handle: u32) -> [u8; 12] {
    let mut packet = [0u8; 12];
    packet[..4].copy_from_slice(&opcode.to_le_bytes());
    packet[4..8].copy_from_slice(&12u32.to_le_bytes());
    packet[8..].copy_from_slice(&handle.to_le_bytes());
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_has_opcode_length_and_handle() {
        assert_eq!(packet(OP_RC_CLOSE_COLOR_BUFFER, 0x0102), [0x1E, 0x27, 0, 0, 12, 0, 0, 0, 2, 1, 0, 0]);
    }
}
