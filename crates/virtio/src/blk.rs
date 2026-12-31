use crate::pci::VirtioDevice;
use crate::queue::{VirtQueue, VirtioMem};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

pub struct VirtioBlk {
    file: Mutex<File>,
    capacity_sectors: u64,
    read_only: bool,
    serial_id: String,
    queue_sizes: [u16; 1],
}

impl VirtioBlk {
    pub fn open<P: AsRef<Path>>(path: P, read_only: bool, serial_id: impl Into<String>) -> std::io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(!read_only);
        // Two emulators writing to one disk would corrupt it, so Windows refuses the second.
        #[cfg(windows)]
        if !read_only {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            options.share_mode(FILE_SHARE_READ);
        }
        let file = options.open(path)?;
        let len = file.metadata()?.len();
        let capacity_sectors = len / 512;
        Ok(Self {
            file: Mutex::new(file),
            capacity_sectors,
            read_only,
            serial_id: serial_id.into(),
            queue_sizes: [256],
        })
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_type(&self) -> u16 {
        2 // VIRTIO_ID_BLOCK
    }

    fn pci_class(&self) -> u32 {
        0x010000 // Mass Storage / SCSI
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_sizes
    }

    fn features(&self) -> u64 {
        let mut f = VIRTIO_BLK_F_BLK_SIZE | VIRTIO_BLK_F_FLUSH;
        if self.read_only {
            f |= VIRTIO_BLK_F_RO;
        }
        f
    }

    fn read_device_config(&self, offset: u64, data: &mut [u8]) {
        // virtio_blk_config:
        // 0x00..0x08: capacity (u64, in 512-byte sectors)
        // 0x14..0x18: blk_size (u32, 512)
        let mut cfg = [0u8; 64];
        cfg[0..8].copy_from_slice(&self.capacity_sectors.to_le_bytes());
        cfg[20..24].copy_from_slice(&512u32.to_le_bytes());

        let start = offset as usize;
        for (i, b) in data.iter_mut().enumerate() {
            *b = cfg.get(start + i).copied().unwrap_or(0);
        }
    }

    fn handle_queue(&self, _queue_idx: usize, queue: &mut VirtQueue, mem: &dyn VirtioMem) -> bool {
        let mut completed = false;
        let mut file = self.file.lock().unwrap();
        let mut scratch = Vec::new();

        while let Some(chain) = queue.pop_avail(mem) {
            if chain.descriptors.len() < 2 {
                queue.push_used(mem, chain.head_index, 0);
                completed = true;
                continue;
            }

            // First descriptor: 16-byte virtio_blk_outhdr (type: u32, reserved: u32, sector: u64)
            let hdr_desc = chain.descriptors[0];
            let mut hdr = [0u8; 16];
            if hdr_desc.len < 16 || mem.read_slice(hdr_desc.addr, &mut hdr).is_err() {
                queue.push_used(mem, chain.head_index, 0);
                completed = true;
                continue;
            }
            let req_type = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

            let status_desc = *chain.descriptors.last().unwrap();
            let data_descs = &chain.descriptors[1..chain.descriptors.len() - 1];

            let mut bytes_written_to_guest: u32 = 0;
            let status: u8 = match req_type {
                VIRTIO_BLK_T_IN => {
                    let mut byte_off = sector.saturating_mul(512);
                    let mut ok = true;
                    for d in data_descs {
                        let len = d.len as usize;
                        if scratch.len() < len {
                            scratch.resize(len, 0);
                        }
                        if file.seek(SeekFrom::Start(byte_off)).is_err()
                            || file.read_exact(&mut scratch[..len]).is_err()
                            || mem.write_slice(d.addr, &scratch[..len]).is_err()
                        {
                            ok = false;
                            break;
                        }
                        byte_off += len as u64;
                        bytes_written_to_guest += d.len;
                    }
                    if ok { VIRTIO_BLK_S_OK } else { VIRTIO_BLK_S_IOERR }
                }
                VIRTIO_BLK_T_OUT => {
                    if self.read_only {
                        VIRTIO_BLK_S_IOERR
                    } else {
                        let mut byte_off = sector.saturating_mul(512);
                        let mut ok = true;
                        for d in data_descs {
                            let len = d.len as usize;
                            if scratch.len() < len {
                                scratch.resize(len, 0);
                            }
                            if mem.read_slice(d.addr, &mut scratch[..len]).is_err()
                                || file.seek(SeekFrom::Start(byte_off)).is_err()
                                || file.write_all(&scratch[..len]).is_err()
                            {
                                ok = false;
                                break;
                            }
                            byte_off += len as u64;
                        }
                        if ok { VIRTIO_BLK_S_OK } else { VIRTIO_BLK_S_IOERR }
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if file.sync_data().is_ok() {
                        VIRTIO_BLK_S_OK
                    } else {
                        VIRTIO_BLK_S_IOERR
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    if let Some(d) = data_descs.first() {
                        let mut id_buf = [0u8; 20];
                        let s = self.serial_id.as_bytes();
                        let n = s.len().min(20);
                        id_buf[..n].copy_from_slice(&s[..n]);
                        let wlen = (d.len as usize).min(20);
                        let _ = mem.write_slice(d.addr, &id_buf[..wlen]);
                        bytes_written_to_guest += wlen as u32;
                    }
                    VIRTIO_BLK_S_OK
                }
                _ => VIRTIO_BLK_S_UNSUPP,
            };

            let _ = mem.write_slice(status_desc.addr, &[status]);
            bytes_written_to_guest += 1;
            queue.push_used(mem, chain.head_index, bytes_written_to_guest);
            completed = true;
        }

        completed
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_writable_disk_cannot_be_opened_twice() {
        let path = std::env::temp_dir().join(format!("emu-blk-{}.img", std::process::id()));
        std::fs::write(&path, [0u8; 1024]).expect("temp file");
        let first = VirtioBlk::open(&path, false, "one").expect("first open");
        assert!(VirtioBlk::open(&path, false, "two").is_err());
        drop(first);
        assert!(VirtioBlk::open(&path, false, "three").is_ok());
        std::fs::remove_file(&path).expect("cleanup");
    }
}
