//! A minimal virtio block driver built on OSTD public safe APIs.
//!
//! PCI configuration space is read through OSTD IoPort, device registers
//! through OSTD IoMem, and every DMA buffer lives in DmaCoherent. The driver
//! follows VirtIO 1.2 CSD01 (sections cited inline) and treats every value
//! that comes from the device as untrusted.
//!
//! Each request moves one 512-byte sector, in or out, or asks the device to
//! flush its cache. The kernel only probes the disk at boot and never writes;
//! writes and flushes happen in the ktest suite alone, so parts of this
//! module are intentionally unused outside tests.

use core::sync::atomic::{Ordering, fence};

use ostd::arch::device::io_port::ReadWriteAccess;
use ostd::io::{IoMem, IoPort};
use ostd::mm::dma::DmaCoherent;
use ostd::mm::io::util::HasVmReaderWriter;
use ostd::mm::{HasPaddr, VmIoOnce, VmReader, VmWriter};
use ostd::prelude::*;
use ostd::sync::Mutex;
use ostd::task::Task;
use ostd::timer::Jiffies;

// The disk layout the tests and the host-side checker share.
#[cfg(ktest)]
#[path = "test_disk_layout.rs"]
mod test_disk_layout;

const PCI_CONFIG_ADDRESS: u16 = 0xcf8;
const PCI_CONFIG_DATA: u16 = 0xcfc;
const PCI_COMMAND: u8 = 0x04;
const PCI_STATUS: u8 = 0x06;
const PCI_CAPABILITIES_PTR: u8 = 0x34;
const PCI_BAR0: u8 = 0x10;
const PCI_COMMAND_MEMORY: u32 = 1 << 1;
const PCI_COMMAND_MASTER: u32 = 1 << 2;
const PCI_STATUS_CAP_LIST: u32 = 1 << 4;
const PCI_CAP_VENDOR: u8 = 0x09;
const PCI_MAX_CAP_HOPS: usize = 48;
// Standard PCI config space is 256 bytes; capabilities live in the vendor
// defined area after the 64-byte header.
const PCI_CONFIG_SPACE_SIZE: usize = 256;
const PCI_BAR_COUNT: u8 = 6;
const VIRTIO_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_CAP_DEVICE_CFG: u8 = 4;
const VIRTIO_VENDOR_ID: u16 = 0x1af4;
const VIRTIO_BLOCK_DEVICE_ID: u16 = 0x1042;

// Common configuration registers, offsets follow the field order in spec
// 4.1.5.3. 64-bit fields are written as two 32-bit halves (spec 4.1.3.1).
const OFF_DEVICE_FEATURE_SELECT: usize = 0x00;
const OFF_DEVICE_FEATURE: usize = 0x04;
const OFF_DRIVER_FEATURE_SELECT: usize = 0x08;
const OFF_DRIVER_FEATURE: usize = 0x0c;
const OFF_DEVICE_STATUS: usize = 0x14;
const OFF_CONFIG_GENERATION: usize = 0x15;
const OFF_QUEUE_SELECT: usize = 0x16;
const OFF_QUEUE_SIZE: usize = 0x18;
const OFF_QUEUE_ENABLE: usize = 0x1c;
const OFF_QUEUE_NOTIFY_OFF: usize = 0x1e;
const OFF_QUEUE_DESC: usize = 0x20;
const OFF_QUEUE_DRIVER: usize = 0x28;
const OFF_QUEUE_DEVICE: usize = 0x30;

// Device status bits (spec 2.1).
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

// VIRTIO_F_VERSION_1 is feature bit 32 (spec section 6), seen as bit 0 of
// the selected upper feature word.
const FEATURE_VERSION_1: u32 = 1;
// Block-device feature bits in the low word (spec 5.2.3).
const FEATURE_BLK_RO: u32 = 1 << 5;
const FEATURE_BLK_FLUSH: u32 = 1 << 9;

// Split ring descriptor flags (spec 2.7).
const DESC_FLAG_NEXT: u16 = 1;
const DESC_FLAG_WRITE: u16 = 2;
const DESC_SIZE: usize = 16;
const HEADER_SIZE: usize = 16;
const SECTOR_SIZE: usize = 512;
// Maximum queue size the spec allows (spec 2.7 limits it to 32768).
const QUEUE_SIZE_MAX: u16 = 32768;
// We use a small ring so the wrap test can exercise index wraparound quickly.
const QUEUE_SIZE_CAP: u16 = 16;
// Every poll runs against a two second deadline on the OSTD timer.
const MAX_POLL_JIFFIES: u64 = 2_000;
// Fallback bound for a timer that stops advancing entirely. A healthy guest
// completes each poll within a handful of timer ticks, far before a million
// task switches, so this cannot fire there; it only fires when nothing else
// can make progress. It is a backstop, not a calibrated measurement.
const MAX_POLL_YIELDS: usize = 1_000_000;
// The device configuration may change under us; retry the generation check a
// bounded number of times (spec 2.5.1).
const CONFIG_GENERATION_RETRIES: usize = 8;

#[cfg_attr(not(ktest), allow(dead_code))]
// VIRTIO_BLK_T_IN (spec 5.2.6.1): read from the disk.
const REQ_TYPE_IN: u32 = 0;
// VIRTIO_BLK_T_OUT (spec 5.2.6.1): write to the disk.
const REQ_TYPE_OUT: u32 = 1;
// VIRTIO_BLK_T_FLUSH (spec 5.2.6.1): no data, sector must be zero.
const REQ_TYPE_FLUSH: u32 = 4;
// The device writes the status byte after the data; a full successful read
// therefore writes exactly data plus one status byte.
const COMPLETION_LEN: u32 = (SECTOR_SIZE + 1) as u32;
// Prefill value for the status byte so a device that never writes it cannot
// leave a zero (success) behind from an earlier request.
const STATUS_UNSET: u8 = 0xff;
// Where the device writes the status byte of a request that carries data:
// after the data area of the request buffer.
const REQ_STATUS_OFFSET: usize = HEADER_SIZE + SECTOR_SIZE;

/// Offset of the status byte in the request buffer. A flush carries no
/// data, so its status byte follows the header directly (spec 5.2.6.1).
/// Preparing the request, pointing the descriptors at it and checking the
/// completion all take the offset from this one function.
#[cfg_attr(not(ktest), allow(dead_code))]
fn status_offset(which: u32) -> usize {
    if which == REQ_TYPE_FLUSH {
        HEADER_SIZE
    } else {
        REQ_STATUS_OFFSET
    }
}

/// How many bytes the device reports for a completed request of this type:
/// the sector and the status byte for a read, the status byte alone for a
/// write or a flush (spec 2.6).
#[cfg_attr(not(ktest), allow(dead_code))]
fn expected_used_len(which: u32) -> u32 {
    if which == REQ_TYPE_IN {
        COMPLETION_LEN
    } else {
        1
    }
}

/// Errors from scanning the PCI bus.
#[cfg_attr(not(ktest), allow(dead_code))]
#[derive(Debug, Clone)]
pub enum PciError {
    PortUnavailable,
    NoVirtioBlockDevice,
}

/// Errors from opening or using the block device. A payload carries the
/// detail shown when the error is printed and nothing else reads it, which
/// the dead-code lint reports; each payload expects that lint so the
/// allowance cannot outlive its use. No variant needs one: the variants only
/// tests construct are built in functions that carry their own allowance.
#[derive(Debug, Clone)]
pub enum BlkError {
    #[expect(dead_code)]
    Pci(PciError),
    #[expect(dead_code)]
    CapabilityWalk(&'static str),
    #[expect(dead_code)]
    Bar(&'static str),
    Map,
    Register,
    #[expect(dead_code)]
    Timeout(&'static str),
    #[expect(dead_code)]
    Protocol(&'static str),
    OutOfRange,
    ReadOnly,
    // A write timed out before its completion arrived. The sector may or may
    // not hold the new data; the driver never retries such a request.
    WriteOutcomeUnknown,
}

/// A write is refused before submission when the device is read-only
/// (spec 5.2.3, 5.2.6.1).
fn check_writable(read_only: bool) -> Result<(), BlkError> {
    if read_only {
        return Err(BlkError::ReadOnly);
    }
    Ok(())
}

/// A flush is refused unless VIRTIO_BLK_F_FLUSH was negotiated (spec 5.2.5.1).
#[cfg_attr(not(ktest), allow(dead_code))]
fn check_flush_supported(supported: bool) -> Result<(), BlkError> {
    if supported {
        Ok(())
    } else {
        Err(BlkError::Protocol("device does not support flush"))
    }
}

fn pci_config_address(bus: u8, device: u8, function: u8, offset: u8) -> u32 {
    0x8000_0000
        | (u32::from(bus) << 16)
        | (u32::from(device) << 11)
        | (u32::from(function) << 8)
        | u32::from(offset & 0xfc)
}

/// Scans the fixed PCI topology for a modern virtio block device. The loop is
/// bounded by the 256x32x8 address space and returns errors instead of hanging.
pub fn find_virtio_block() -> Result<(u8, u8, u8, u16), PciError> {
    let config_address = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_ADDRESS)
        .map_err(|_| PciError::PortUnavailable)?;
    let config_data = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_DATA)
        .map_err(|_| PciError::PortUnavailable)?;

    for bus in 0..=u8::MAX {
        for device in 0..32u8 {
            for function in 0..8u8 {
                config_address.write(pci_config_address(bus, device, function, 0));
                let id = config_data.read();
                if id as u16 != VIRTIO_VENDOR_ID {
                    continue;
                }
                let device_id = (id >> 16) as u16;
                if device_id == VIRTIO_BLOCK_DEVICE_ID {
                    return Ok((bus, device, function, device_id));
                }
            }
        }
    }
    Err(PciError::NoVirtioBlockDevice)
}

/// Validates one vendor capability before it is used. Everything except
/// `ptr` originates from the device and is untrusted. Returns an error when
/// the capability cannot be trusted or does not fit config space.
fn validate_capability(
    ptr: u8,
    cfg_type: u8,
    cap_len: u8,
    bar: u8,
    offset: u32,
    length: u32,
) -> Result<(), BlkError> {
    // PCI capabilities are dword aligned (bits 1:0 of the pointer are
    // reserved and must be zero).
    if !ptr.is_multiple_of(4) {
        return Err(BlkError::CapabilityWalk("capability pointer is unaligned"));
    }
    if usize::from(ptr) < 0x40 {
        return Err(BlkError::CapabilityWalk(
            "capability pointer inside the standard header",
        ));
    }
    // The whole capability must fit inside config space.
    let end = usize::from(ptr)
        .checked_add(usize::from(cap_len))
        .ok_or(BlkError::CapabilityWalk("capability length overflows"))?;
    if end > PCI_CONFIG_SPACE_SIZE {
        return Err(BlkError::CapabilityWalk(
            "capability extends past config space",
        ));
    }
    // struct virtio_pci_cap is 16 bytes; the notify capability carries four
    // more bytes for the multiplier (spec 4.1.4.1, 4.1.4.4).
    let min_len = if cfg_type == VIRTIO_CAP_NOTIFY_CFG {
        20
    } else {
        16
    };
    if usize::from(cap_len) < min_len {
        return Err(BlkError::CapabilityWalk("capability length too small"));
    }
    if bar >= PCI_BAR_COUNT {
        return Err(BlkError::Bar("capability points past the BARs"));
    }
    // The declared extent must not overflow a u64 when added to a BAR base.
    let extent = u64::from(offset).checked_add(u64::from(length));
    if extent.is_none() {
        return Err(BlkError::CapabilityWalk("capability extent overflows"));
    }
    Ok(())
}

/// True for the three capability types this driver consumes. Reserved
/// values (spec 4.1.4) and known but unused structures are ignored.
fn is_cap_type_used(cfg_type: u8) -> bool {
    matches!(
        cfg_type,
        VIRTIO_CAP_COMMON_CFG | VIRTIO_CAP_NOTIFY_CFG | VIRTIO_CAP_DEVICE_CFG
    )
}

/// Holds the two PCI configuration ports for one device so config space can
/// be read and written without reacquiring them.
struct PciAccess {
    address_port: IoPort<u32, ReadWriteAccess>,
    data_port: IoPort<u32, ReadWriteAccess>,
    bus: u8,
    device: u8,
    function: u8,
}

impl PciAccess {
    fn open(bus: u8, device: u8, function: u8) -> Result<Self, PciError> {
        let address_port = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_ADDRESS)
            .map_err(|_| PciError::PortUnavailable)?;
        let data_port = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_DATA)
            .map_err(|_| PciError::PortUnavailable)?;
        Ok(Self {
            address_port,
            data_port,
            bus,
            device,
            function,
        })
    }

    fn read_word(&self, offset: u8) -> u32 {
        self.address_port.write(pci_config_address(
            self.bus,
            self.device,
            self.function,
            offset,
        ));
        self.data_port.read()
    }

    fn write_word(&self, offset: u8, value: u32) {
        self.address_port.write(pci_config_address(
            self.bus,
            self.device,
            self.function,
            offset,
        ));
        self.data_port.write(value);
    }
}

/// One vendor capability describing where a device structure lives in a BAR.
#[derive(Debug)]
struct VirtioCap {
    bar: u8,
    offset: u32,
    length: u32,
    // Only meaningful for the notify capability.
    multiplier: u32,
}

#[derive(Debug, Default)]
struct VirtioCaps {
    common: Option<VirtioCap>,
    notify: Option<VirtioCap>,
    device: Option<VirtioCap>,
}

impl VirtioCaps {
    fn common(&self) -> Result<&VirtioCap, BlkError> {
        self.common.as_ref().ok_or(BlkError::CapabilityWalk(
            "no common configuration capability",
        ))
    }

    fn notify(&self) -> Result<&VirtioCap, BlkError> {
        self.notify
            .as_ref()
            .ok_or(BlkError::CapabilityWalk("no notify capability"))
    }

    fn device(&self) -> Result<&VirtioCap, BlkError> {
        self.device.as_ref().ok_or(BlkError::CapabilityWalk(
            "no device configuration capability",
        ))
    }
}

impl PciAccess {
    /// Walks the vendor capability list. The walk is bounded by a hop limit
    /// and a visited set so a looping or malformed list fails instead of
    /// hanging (spec 4.1.4, 4.1.5.1.1). All pointer arithmetic uses checked
    /// operations on device-derived values.
    fn walk_caps(&self) -> Result<VirtioCaps, BlkError> {
        // The status register occupies the upper half of the dword at 0x04.
        let status_word = self.read_word(PCI_STATUS) >> 16;
        if status_word & PCI_STATUS_CAP_LIST == 0 {
            return Err(BlkError::CapabilityWalk("device has no capability list"));
        }
        // The capabilities pointer is the first byte of the dword at 0x34.
        let mut ptr = (self.read_word(PCI_CAPABILITIES_PTR) & 0xff) as u8;
        let mut seen = [0u8; PCI_MAX_CAP_HOPS];
        let mut caps = VirtioCaps::default();
        let mut hops = 0;
        while ptr != 0 {
            if ptr < 0x40 || hops >= PCI_MAX_CAP_HOPS {
                return Err(BlkError::CapabilityWalk(
                    "capability pointer out of range or too many hops",
                ));
            }
            if seen[..hops].contains(&ptr) {
                return Err(BlkError::CapabilityWalk("capability list loops"));
            }
            seen[hops] = ptr;
            hops += 1;

            let base = self.read_word(ptr);
            if base as u8 == PCI_CAP_VENDOR {
                let cfg_type = (base >> 24) as u8;
                let cap_len = ((base >> 16) & 0xff) as u8;
                // Offsets within the capability, checked because the pointer
                // is device-supplied.
                let offset_word_off = ptr
                    .checked_add(8)
                    .ok_or(BlkError::CapabilityWalk("offset overflows"))?;
                let length_word_off = ptr
                    .checked_add(12)
                    .ok_or(BlkError::CapabilityWalk("length overflows"))?;
                let offset = self.read_word(offset_word_off);
                let length = self.read_word(length_word_off);
                // The bar field is the first byte of the dword at ptr+4
                // (struct virtio_pci_cap, spec 4.1.4.1).
                let bar_word_off = ptr
                    .checked_add(4)
                    .ok_or(BlkError::CapabilityWalk("bar overflows"))?;
                let bar = self.read_word(bar_word_off) as u8;
                // Spec 4.1.4: reserved cfg_type values are ignored, and a
                // structure this driver cannot use is skipped rather than
                // fatal. Only a missing required structure fails the open.
                if !is_cap_type_used(cfg_type)
                    || validate_capability(ptr, cfg_type, cap_len, bar, offset, length).is_err()
                {
                    ptr = ((base >> 8) & 0xff) as u8;
                    continue;
                }
                // The multiplier exists only on notify capabilities; other
                // types never read past their own 16 bytes (spec 4.1.4.1).
                let multiplier = if cfg_type == VIRTIO_CAP_NOTIFY_CFG {
                    self.read_word(
                        ptr.checked_add(16)
                            .ok_or(BlkError::CapabilityWalk("multiplier overflows"))?,
                    )
                } else {
                    0
                };
                let cap = VirtioCap {
                    bar,
                    offset,
                    length,
                    multiplier,
                };
                // Reserved cfg_type values are skipped, and when a device
                // offers several structures of one type the first in the
                // list wins (spec 4.1.4).
                match cfg_type {
                    VIRTIO_CAP_COMMON_CFG if caps.common.is_none() => caps.common = Some(cap),
                    VIRTIO_CAP_NOTIFY_CFG if caps.notify.is_none() => caps.notify = Some(cap),
                    VIRTIO_CAP_DEVICE_CFG if caps.device.is_none() => caps.device = Some(cap),
                    _ => {}
                }
            }
            ptr = ((base >> 8) & 0xff) as u8;
        }
        Ok(caps)
    }

    /// Decodes the base of one memory BAR, combining the high word for
    /// 64-bit BARs (spec 4.1.4.1 allows any BAR for a capability).
    fn bar_base(&self, bar: u8) -> Result<u64, BlkError> {
        if bar >= PCI_BAR_COUNT {
            return Err(BlkError::Bar("bar index out of range"));
        }
        let low = self.read_word(PCI_BAR0 + 4 * bar);
        if low & 0x1 != 0 {
            return Err(BlkError::Bar("i/o space BAR not supported"));
        }
        let base = u64::from(low & 0xffff_fff0);
        if (low >> 1) & 0x3 == 0x2 {
            let upper = bar
                .checked_add(1)
                .ok_or(BlkError::Bar("BAR index overflow"))?;
            if upper >= PCI_BAR_COUNT {
                return Err(BlkError::Bar("64-bit BAR has no upper word"));
            }
            let high = u64::from(self.read_word(PCI_BAR0 + 4 * upper));
            Ok(base | (high << 32))
        } else {
            Ok(base)
        }
    }
}

/// Maps one capability's declared range inside its BAR.
///
/// BAR sizes are not probed: probing requires writing to the BAR registers
/// with decoding disabled, which this driver does not do. The mapping is
/// bounded only by the OSTD I/O memory allocator windows and by the checks
/// in `validate_capability`.
fn map_cap(pci: &PciAccess, cap: &VirtioCap, min_length: u32) -> Result<IoMem, BlkError> {
    if cap.length < min_length {
        return Err(BlkError::CapabilityWalk("capability length too small"));
    }
    let base = pci.bar_base(cap.bar)?;
    let start = base
        .checked_add(u64::from(cap.offset))
        .ok_or(BlkError::CapabilityWalk("mapping address overflows"))?;
    let end = start
        .checked_add(u64::from(cap.length))
        .ok_or(BlkError::CapabilityWalk("mapping end overflows"))?;
    if end > usize::MAX as u64 {
        return Err(BlkError::CapabilityWalk(
            "mapping does not fit the platform",
        ));
    }
    IoMem::acquire(start as usize..end as usize).map_err(|_| BlkError::Map)
}

fn deadline() -> Jiffies {
    let mut d = Jiffies::elapsed();
    d.add(MAX_POLL_JIFFIES);
    d
}

fn poll_expired(d: &Jiffies, yields: usize) -> bool {
    Jiffies::elapsed().as_u64() >= d.as_u64() || yields > MAX_POLL_YIELDS
}

fn set_status(common: &IoMem, status: u8) -> Result<(), BlkError> {
    common
        .write_once::<u8>(OFF_DEVICE_STATUS, &status)
        .map_err(|_| BlkError::Register)
}

#[cfg_attr(not(ktest), allow(dead_code))]
/// Validates a used ring completion without touching any hardware, so the
/// rules can be tested directly. `id` must match the single chain head the
/// driver submits, the status byte must be zero, and a full successful read
/// writes exactly data plus the status byte.
fn check_completion(id: u32, len: u32, status: u8) -> Result<(), BlkError> {
    check_completion_with_len(id, len, status, COMPLETION_LEN)
}

/// Extracts the rules a completion must satisfy. Kept pure so the rules
/// can be tested without hardware.
fn check_completion_with_len(
    id: u32,
    len: u32,
    status: u8,
    expected_len: u32,
) -> Result<(), BlkError> {
    if id != 0 {
        return Err(BlkError::Protocol(
            "used ring id does not match the request",
        ));
    }
    if status != 0 {
        return Err(BlkError::Protocol("device reported an error status"));
    }
    if len != expected_len {
        return Err(BlkError::Protocol("used ring length is unexpected"));
    }
    Ok(())
}

#[cfg_attr(not(ktest), allow(dead_code))]
/// The used ring index must advance by exactly one per request; anything
/// else means we have lost sync with the device.
fn check_used_index(seen: u16, expected: u16) -> Result<(), BlkError> {
    if seen != expected {
        return Err(BlkError::Protocol("used ring index jumped unexpectedly"));
    }
    Ok(())
}

/// A virtio block device over PCI. One request at a time.
#[cfg_attr(not(ktest), allow(dead_code))]
pub struct VirtioBlk {
    common: IoMem,
    notify: IoMem,
    notify_queue_offset: usize,
    queue_size: u16,
    // The DMA allocations are Options so a failed reset can deliberately leak
    // them instead of freeing memory the device may still be writing to.
    driver_area: Option<DmaCoherent>,
    device_area: Option<DmaCoherent>,
    req_buffer: Option<DmaCoherent>,
    desc_bytes: usize,
    avail_idx: u16,
    last_used_idx: u16,
    capacity: u64,
    read_only: bool,
    flush_supported: bool,
    dead: bool,
}

/// Cleans up a half-finished open: reset the device with a bounded poll and
/// free the DMA memory only when the reset was confirmed; otherwise leak it
/// on purpose. Dropping the guard with all fields taken is a no-op.
struct OpenGuard {
    common: Option<IoMem>,
    driver_area: Option<DmaCoherent>,
    device_area: Option<DmaCoherent>,
    req_buffer: Option<DmaCoherent>,
}

impl OpenGuard {
    fn common(&self) -> Result<&IoMem, BlkError> {
        self.common
            .as_ref()
            .ok_or(BlkError::Protocol("guard common mapping missing"))
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let Some(common) = self.common.take() else {
            return;
        };
        let confirmed = VirtioBlk::reset_and_confirm(&common);
        let areas = [
            self.driver_area.take(),
            self.device_area.take(),
            self.req_buffer.take(),
        ];
        for area in areas.into_iter().flatten() {
            if confirmed {
                drop(area);
            } else {
                core::mem::forget(area);
            }
        }
    }
}

impl VirtioBlk {
    /// Finds the device, brings it through the spec init sequence and sets up
    /// queue 0. Every failure path after the device is touched goes through
    /// the OpenGuard, so no path can skip the reset-or-leak rule.
    pub fn open() -> Result<Self, BlkError> {
        let (bus, device, function, _) = find_virtio_block().map_err(BlkError::Pci)?;
        let pci = PciAccess::open(bus, device, function).map_err(BlkError::Pci)?;

        // Enable memory space and bus mastering with a read-modify-write of
        // the command register only; the status register is never written so
        // its bits cannot be cleared by accident.
        let command = pci.read_word(PCI_COMMAND);
        pci.write_word(
            PCI_COMMAND,
            command | PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER,
        );

        let caps = pci.walk_caps()?;
        let common_cap = caps.common()?;
        let notify_cap = caps.notify()?;
        let device_cap = caps.device()?;

        let common = map_cap(&pci, common_cap, 0x38)?;
        let mut guard = OpenGuard {
            common: Some(common),
            driver_area: None,
            device_area: None,
            req_buffer: None,
        };
        // Clone the mapping handle so the guard keeps its own for cleanup.
        let common = guard.common()?.clone();

        // Reset and wait for the device to acknowledge it (spec 2.4, 4.1.5.3).
        common
            .write_once::<u8>(OFF_DEVICE_STATUS, &0)
            .map_err(|_| BlkError::Register)?;
        let mut yields = 0usize;
        let d = deadline();
        loop {
            let status: u8 = common
                .read_once(OFF_DEVICE_STATUS)
                .map_err(|_| BlkError::Register)?;
            if status == 0 {
                break;
            }
            if poll_expired(&d, yields) {
                return Err(BlkError::Timeout("device reset"));
            }
            yields += 1;
            Task::yield_now();
        }

        set_status(&common, STATUS_ACKNOWLEDGE | STATUS_DRIVER)?;

        // Read the device's feature bits. Errors from here on leave the
        // cleanup to the guard.
        common
            .write_once::<u32>(OFF_DEVICE_FEATURE_SELECT, &0)
            .map_err(|_| BlkError::Register)?;
        let features_low: u32 = common
            .read_once(OFF_DEVICE_FEATURE)
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_DEVICE_FEATURE_SELECT, &1)
            .map_err(|_| BlkError::Register)?;
        let features_high: u32 = common
            .read_once(OFF_DEVICE_FEATURE)
            .map_err(|_| BlkError::Register)?;
        // Feature negotiation (spec 2.2.3, section 6, 5.2.3): accept
        // VIRTIO_F_VERSION_1 and the two block features this driver
        // implements. A device that does not offer VIRTIO_F_VERSION_1 is
        // legacy and out of scope.
        if features_high & FEATURE_VERSION_1 == 0 {
            return Err(BlkError::Protocol(
                "device does not offer VIRTIO_F_VERSION_1",
            ));
        }
        // VIRTIO_BLK_F_RO (bit 5): the device is read-only. Accept it when
        // offered and refuse writes before anything is submitted (spec
        // 5.2.6.1).
        let read_only = features_low & FEATURE_BLK_RO != 0;
        // VIRTIO_BLK_F_FLUSH (bit 9): the driver can send a flush request, so
        // it accepts the feature when offered and refuses flush() otherwise
        // (spec 5.2.5.1). With it negotiated the device may keep a write-back
        // cache, so a completed write is not known to be durable until a
        // flush has completed too.
        let flush_supported = features_low & FEATURE_BLK_FLUSH != 0;
        let driver_low = (if read_only { FEATURE_BLK_RO } else { 0 })
            | (if flush_supported {
                FEATURE_BLK_FLUSH
            } else {
                0
            });
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE_SELECT, &0)
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE, &driver_low)
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE_SELECT, &1)
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE, &FEATURE_VERSION_1)
            .map_err(|_| BlkError::Register)?;

        set_status(
            &common,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        )?;
        let status: u8 = common
            .read_once(OFF_DEVICE_STATUS)
            .map_err(|_| BlkError::Register)?;
        if status & STATUS_FEATURES_OK == 0 {
            return Err(BlkError::Protocol("device rejected the feature set"));
        }

        // Queue setup (spec 4.1.5.3, 2.7). Every device value is checked.
        common
            .write_once::<u16>(OFF_QUEUE_SELECT, &0)
            .map_err(|_| BlkError::Register)?;
        let max_size: u16 = common
            .read_once(OFF_QUEUE_SIZE)
            .map_err(|_| BlkError::Register)?;
        if max_size == 0 || !max_size.is_power_of_two() || max_size > QUEUE_SIZE_MAX {
            return Err(BlkError::Protocol("queue 0 size is unusable"));
        }
        let queue_size = max_size.min(QUEUE_SIZE_CAP);
        common
            .write_once::<u16>(OFF_QUEUE_SIZE, &queue_size)
            .map_err(|_| BlkError::Register)?;

        // DMA areas: descriptors and the available ring form the driver
        // area, the used ring lives in its own device area.
        guard.driver_area = Some(DmaCoherent::alloc(1, true).map_err(|_| BlkError::Register)?);
        guard.device_area = Some(DmaCoherent::alloc(1, true).map_err(|_| BlkError::Register)?);
        guard.req_buffer = Some(DmaCoherent::alloc(1, true).map_err(|_| BlkError::Register)?);
        let driver_area = guard
            .driver_area
            .as_ref()
            .ok_or(BlkError::Protocol("driver area missing"))?;
        let device_area = guard
            .device_area
            .as_ref()
            .ok_or(BlkError::Protocol("device area missing"))?;

        let desc_bytes = DESC_SIZE * queue_size as usize;
        let driver_base = u64::try_from(driver_area.paddr()).unwrap_or(u64::MAX);
        let device_base = u64::try_from(device_area.paddr()).unwrap_or(u64::MAX);
        // 64-bit fields are written as low half then high half with 32-bit
        // accesses (spec 4.1.3.1).
        common
            .write_once::<u32>(OFF_QUEUE_DESC, &(driver_base as u32))
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_QUEUE_DESC + 4, &((driver_base >> 32) as u32))
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(
                OFF_QUEUE_DRIVER,
                &((driver_base + desc_bytes as u64) as u32),
            )
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(
                OFF_QUEUE_DRIVER + 4,
                &(((driver_base + desc_bytes as u64) >> 32) as u32),
            )
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_QUEUE_DEVICE, &(device_base as u32))
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_QUEUE_DEVICE + 4, &((device_base >> 32) as u32))
            .map_err(|_| BlkError::Register)?;

        let notify_off: u16 = common
            .read_once(OFF_QUEUE_NOTIFY_OFF)
            .map_err(|_| BlkError::Register)?;
        let multiplier = notify_cap.multiplier;
        if multiplier != 0 && (!multiplier.is_power_of_two() || multiplier > 4096) {
            return Err(BlkError::Protocol("notify multiplier is invalid"));
        }
        // The notify window this queue needs must fit the capability length
        // (spec 4.1.4.4: cap.length >= queue_notify_off * multiplier + 2).
        let needed = u64::from(notify_off) * u64::from(multiplier) + 2;
        if u64::from(notify_cap.length) < needed {
            return Err(BlkError::CapabilityWalk(
                "notify capability is too short for this queue",
            ));
        }
        let notify_base = pci.bar_base(notify_cap.bar)?;
        let notify_start = notify_base
            .checked_add(u64::from(notify_cap.offset))
            .ok_or(BlkError::CapabilityWalk("notify mapping overflows"))?;
        let notify_end = notify_start
            .checked_add(needed)
            .ok_or(BlkError::CapabilityWalk("notify mapping overflows"))?;
        let notify = IoMem::acquire(notify_start as usize..notify_end as usize)
            .map_err(|_| BlkError::Map)?;
        let notify_queue_offset = u64::from(notify_off) as usize * multiplier as usize;

        // Enable the queue, then mark the driver ready.
        common
            .write_once::<u16>(OFF_QUEUE_ENABLE, &1)
            .map_err(|_| BlkError::Register)?;
        set_status(
            &common,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        )?;

        // The disk capacity is a 64-bit device configuration field: read it
        // as two 32-bit halves behind the configuration generation check
        // (spec 4.1.3.1, 2.5.1).
        let device_cfg = map_cap(&pci, device_cap, 8)?;
        let mut capacity = None;
        for _ in 0..CONFIG_GENERATION_RETRIES {
            let before: u8 = common
                .read_once(OFF_CONFIG_GENERATION)
                .map_err(|_| BlkError::Register)?;
            let low: u32 = device_cfg.read_once(0).map_err(|_| BlkError::Register)?;
            let high: u32 = device_cfg.read_once(4).map_err(|_| BlkError::Register)?;
            let after: u8 = common
                .read_once(OFF_CONFIG_GENERATION)
                .map_err(|_| BlkError::Register)?;
            if before == after {
                capacity = Some(u64::from(low) | (u64::from(high) << 32));
                break;
            }
        }
        let capacity = capacity.ok_or(BlkError::Timeout("capacity stayed unstable"))?;
        if capacity == 0 || capacity > (1u64 << 48) {
            return Err(BlkError::Protocol("disk capacity is implausible"));
        }

        // Hand ownership over to the driver; the guard now holds nothing.
        let (driver_area, device_area, req_buffer) = (
            guard.driver_area.take(),
            guard.device_area.take(),
            guard.req_buffer.take(),
        );
        let common = guard
            .common
            .take()
            .ok_or(BlkError::Protocol("guard common mapping missing"))?;
        // The PCI config ports are only needed for discovery and setup, so
        // `pci` is released when this function returns.
        Ok(Self {
            common,
            notify,
            notify_queue_offset,
            queue_size,
            driver_area,
            device_area,
            req_buffer,
            desc_bytes,
            avail_idx: 0,
            last_used_idx: 0,
            capacity,
            read_only,
            flush_supported,
            dead: false,
        })
    }

    /// Writes 0 to device_status and waits a bounded time for the device to
    /// clear its status (spec 2.4.2).
    fn reset_and_confirm(common: &IoMem) -> bool {
        if common.write_once::<u8>(OFF_DEVICE_STATUS, &0).is_err() {
            return false;
        }
        let d = deadline();
        let mut yields = 0usize;
        while !poll_expired(&d, yields) {
            if let Ok(0) = common.read_once::<u8>(OFF_DEVICE_STATUS) {
                return true;
            }
            yields += 1;
            Task::yield_now();
        }
        false
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn queue_size(&self) -> u16 {
        self.queue_size
    }

    #[cfg_attr(not(ktest), allow(dead_code))]
    fn dma_ref(area: &Option<DmaCoherent>) -> Result<&DmaCoherent, BlkError> {
        area.as_ref().ok_or(BlkError::Protocol("driver is dead"))
    }

    #[cfg_attr(not(ktest), allow(dead_code))]
    fn write_desc(
        &self,
        index: usize,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) -> Result<(), BlkError> {
        let area = Self::dma_ref(&self.driver_area)?;
        let mut w = area.writer();
        w.skip(index * DESC_SIZE);
        w.write_val::<u64>(&addr).map_err(|_| BlkError::Register)?;
        w.write_val::<u32>(&len).map_err(|_| BlkError::Register)?;
        w.write_val::<u16>(&flags).map_err(|_| BlkError::Register)?;
        w.write_val::<u16>(&next).map_err(|_| BlkError::Register)?;
        Ok(())
    }

    /// Fills the request buffer: header, data area, and the status byte
    /// marked unset at the offset `status_offset` gives for this request
    /// type, so a stale device response or leftover data cannot look like a
    /// fresh result.
    ///
    /// `payload` is written into the data area. Without one, the area is
    /// zeroed for requests that carry data and left alone for a flush, which
    /// carries none (spec 5.2.6.1).
    fn fill_request_buffer(
        dma: &DmaCoherent,
        req_type: u32,
        sector: u64,
        payload: Option<&[u8]>,
    ) -> Result<(), BlkError> {
        // Fill the request header (spec 5.2.6.1): type, reserved, sector.
        let mut header = [0u8; HEADER_SIZE];
        header[0..4].copy_from_slice(&req_type.to_le_bytes());
        header[8..16].copy_from_slice(&sector.to_le_bytes());
        let mut w = dma.writer();
        let copied = w.write(&mut VmReader::from(&header[..]));
        if copied != HEADER_SIZE {
            return Err(BlkError::Protocol("request header write was short"));
        }
        match payload {
            Some(bytes) => {
                let copied = w.write(&mut VmReader::from(bytes));
                if copied != SECTOR_SIZE {
                    return Err(BlkError::Protocol("request data write was short"));
                }
            }
            None if req_type != REQ_TYPE_FLUSH => {
                // Clear the data area so a device that writes nothing cannot
                // return the previous sector's contents as this request's.
                let cleared = w.fill_zeros(SECTOR_SIZE);
                if cleared != SECTOR_SIZE {
                    return Err(BlkError::Protocol("data area clear was short"));
                }
            }
            None => {}
        }
        // Mark the status byte unset, at the same offset the completion is
        // read from later.
        let mut w = dma.writer();
        w.skip(status_offset(req_type));
        w.write_once::<u8>(&STATUS_UNSET)
            .map_err(|_| BlkError::Register)?;
        Ok(())
    }

    /// Runs one request to completion. `which` is REQ_TYPE_IN, REQ_TYPE_OUT
    /// or REQ_TYPE_FLUSH, and `payload` is the data to write. Exactly one
    /// request is in flight at a time; descriptors 0 to 2 carry the header,
    /// the data and the status byte. Any failure after the request is made
    /// available marks the driver dead, so a half-finished request can never
    /// be mistaken for a finished one.
    fn run_request(
        &mut self,
        which: u32,
        sector: u64,
        payload: Option<&[u8]>,
    ) -> Result<(), BlkError> {
        if self.dead {
            return Err(BlkError::Protocol("driver is dead"));
        }
        // Checks that need no request: a read-only device takes no writes
        // (spec 5.2.6.1), and no request may reach past the capacity. A flush
        // has no sector.
        if which == REQ_TYPE_OUT {
            check_writable(self.read_only)?;
        }
        if which != REQ_TYPE_FLUSH && sector >= self.capacity {
            return Err(BlkError::OutOfRange);
        }
        let req = Self::dma_ref(&self.req_buffer)?;
        Self::fill_request_buffer(req, which, sector, payload)?;

        // Chain: header (device reads), data (written by the device for a
        // read, read by it for a write), status (device writes). A flush
        // carries no data area at all (spec 5.2.6.1).
        let req_base = u64::try_from(req.paddr()).unwrap_or(u64::MAX);
        let status_addr = req_base + status_offset(which) as u64;
        if which == REQ_TYPE_FLUSH {
            // Header plus status only; a flush carries no data area.
            self.write_desc(0, req_base, HEADER_SIZE as u32, DESC_FLAG_NEXT, 1)?;
            self.write_desc(1, status_addr, 1, DESC_FLAG_WRITE, 0)?;
        } else {
            self.write_desc(0, req_base, HEADER_SIZE as u32, DESC_FLAG_NEXT, 1)?;
            let data_flags = if which == REQ_TYPE_IN {
                DESC_FLAG_NEXT | DESC_FLAG_WRITE
            } else {
                DESC_FLAG_NEXT
            };
            self.write_desc(
                1,
                req_base + HEADER_SIZE as u64,
                SECTOR_SIZE as u32,
                data_flags,
                2,
            )?;
            self.write_desc(2, status_addr, 1, DESC_FLAG_WRITE, 0)?;
        }

        // Put the chain head in the available ring.
        let driver = Self::dma_ref(&self.driver_area)?;
        let slot = (self.avail_idx % self.queue_size) as usize;
        let ring_off = self.desc_bytes + 4 + 2 * slot;
        {
            let mut w = driver.writer();
            w.skip(ring_off);
            w.write_once::<u16>(&0).map_err(|_| BlkError::Register)?;
        }
        fence(Ordering::Release);

        // Before publishing, the used ring must already be in step with our
        // own bookkeeping. Anything else means we lost a completion.
        if self.used_index_in_sync().is_err() {
            self.mark_dead();
            return Err(BlkError::Protocol(
                "used ring is out of step before publish",
            ));
        }

        // Publish the new available index, notify, and wait for the
        // completion. Every failure from here on goes through one place
        // that marks the driver dead, because a request is in flight.
        let next_avail = self.avail_idx.wrapping_add(1);
        let expected_used = self.last_used_idx.wrapping_add(1);
        if let Err(e) = self.publish_and_wait(driver, req, next_avail, expected_used, which) {
            self.mark_dead();
            return Err(e);
        }
        self.avail_idx = next_avail;
        self.last_used_idx = expected_used;
        Ok(())
    }

    /// Reads one 512-byte sector into `out`.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn read_sector(
        &mut self,
        sector: u64,
        out: &mut [u8; SECTOR_SIZE],
    ) -> Result<(), BlkError> {
        self.run_request(REQ_TYPE_IN, sector, None)?;
        let req = Self::dma_ref(&self.req_buffer)?;
        // Copy the sector out of DMA memory. The completion was already
        // checked, but a short copy still means the device lied.
        let mut rd = req.reader();
        rd.skip(HEADER_SIZE);
        rd.limit(SECTOR_SIZE);
        let mut w = VmWriter::from(&mut out[..]);
        let copied = rd.read(&mut w);
        if copied != SECTOR_SIZE {
            self.mark_dead();
            return Err(BlkError::Protocol("sector read was short"));
        }
        Ok(())
    }

    /// Writes one 512-byte sector from `data`. Requires a writable device;
    /// a read-only one is refused before anything is submitted. If the
    /// completion does not arrive in time the sector may or may not hold the
    /// new data, which `WriteOutcomeUnknown` reports. The driver is dead
    /// afterwards, so a timed-out write is never retried.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn write_sector(&mut self, sector: u64, data: &[u8; SECTOR_SIZE]) -> Result<(), BlkError> {
        match self.run_request(REQ_TYPE_OUT, sector, Some(&data[..])) {
            Err(BlkError::Timeout(_)) => Err(BlkError::WriteOutcomeUnknown),
            other => other,
        }
    }

    /// Asks the device to flush its write-back cache. Only valid when
    /// VIRTIO_BLK_F_FLUSH was negotiated; otherwise flushes are not allowed
    /// (spec 5.2.5.1) and the call fails without touching the device.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn flush(&mut self) -> Result<(), BlkError> {
        check_flush_supported(self.flush_supported)?;
        self.run_request(REQ_TYPE_FLUSH, 0, None)
    }

    /// True when the device negotiated VIRTIO_BLK_F_RO and takes no writes.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// True when the device negotiated VIRTIO_BLK_F_FLUSH and accepts a
    /// flush request.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn flush_supported(&self) -> bool {
        self.flush_supported
    }

    /// Reads used.idx from the device area without touching anything else.
    fn used_index(device: &DmaCoherent) -> Result<u16, BlkError> {
        fence(Ordering::Acquire);
        let mut r = device.reader();
        r.skip(2);
        r.read_once().map_err(|_| BlkError::Register)
    }

    /// The used ring must already equal our own index before a request is
    /// published; otherwise we are out of step with the device.
    fn used_index_in_sync(&self) -> Result<(), BlkError> {
        let device = Self::dma_ref(&self.device_area)?;
        let seen = Self::used_index(device)?;
        if seen != self.last_used_idx {
            return Err(BlkError::Protocol("used ring index is not in sync"));
        }
        Ok(())
    }

    /// Publishes the available index, notifies the device, then waits for
    /// exactly the completion of this request. `next_avail` comes from our
    /// own available counter and `expected_used` from the used counter; the
    /// two never share a value. Any protocol or timeout problem returns an
    /// error; the caller marks the driver dead.
    fn publish_and_wait(
        &self,
        driver: &DmaCoherent,
        req: &DmaCoherent,
        next_avail: u16,
        expected_used: u16,
        which: u32,
    ) -> Result<(), BlkError> {
        {
            let mut w = driver.writer();
            w.skip(self.desc_bytes + 2);
            w.write_once::<u16>(&next_avail)
                .map_err(|_| BlkError::Register)?;
        }
        fence(Ordering::Release);
        self.notify
            .write_once::<u16>(self.notify_queue_offset, &0)
            .map_err(|_| BlkError::Register)?;

        // Poll the used ring; the device writes used entries after it is
        // done with our buffers (spec 2.7.13).
        let device = Self::dma_ref(&self.device_area)?;
        let d = deadline();
        let mut yields = 0usize;
        loop {
            let seen = Self::used_index(device)?;
            if seen != self.last_used_idx {
                check_used_index(seen, expected_used)?;
                break;
            }
            if poll_expired(&d, yields) {
                return Err(BlkError::Timeout("used ring never advanced"));
            }
            yields += 1;
            Task::yield_now();
        }
        fence(Ordering::Acquire);

        // Read and validate the used element; id and length come from the
        // device and are untrusted.
        let elem_slot = (self.last_used_idx % self.queue_size) as usize;
        let mut r = device.reader();
        r.skip(4 + 8 * elem_slot);
        let id: u32 = r.read_once().map_err(|_| BlkError::Register)?;
        let len: u32 = r.read_once().map_err(|_| BlkError::Register)?;
        let mut rr = req.reader();
        rr.skip(status_offset(which));
        let status: u8 = rr.read_once().map_err(|_| BlkError::Register)?;
        // The used length counts the bytes the device wrote into the buffers.
        check_completion_with_len(id, len, status, expected_used_len(which))
    }

    #[cfg_attr(not(ktest), allow(dead_code))]
    fn mark_dead(&mut self) {
        // Reset with a bounded poll; only free DMA memory when the reset was
        // confirmed, otherwise forget it so it stays allocated.
        if !Self::reset_and_confirm(&self.common) {
            if let Some(area) = self.driver_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.device_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.req_buffer.take() {
                core::mem::forget(area);
            }
        }
        self.dead = true;
    }
}

// OSTD never recycles acquired MMIO ranges, and a block device belongs to
// the kernel as a whole, so the driver is opened once and kept for the
// lifetime of the kernel. A failed open consumes MMIO ranges too, so the
// first failure is remembered and never retried.
static DISK: Mutex<Option<VirtioBlk>> = Mutex::new(None);
static OPEN_FAILED: Mutex<Option<BlkError>> = Mutex::new(None);

/// Runs `f` with the block device, opening it on first use. A missing or
/// broken disk surfaces as an error; the caller decides whether to stop. A
/// failed open is remembered and reported again without retrying, because
/// the consumed MMIO ranges cannot be reclaimed.
pub fn with_disk<R>(f: impl FnOnce(&mut VirtioBlk) -> R) -> Result<R, BlkError> {
    let mut guard = DISK.lock();
    if guard.is_none() {
        let failed = OPEN_FAILED.lock();
        if let Some(e) = failed.as_ref() {
            return Err(e.clone());
        }
        drop(failed);
        match VirtioBlk::open() {
            Ok(disk) => *guard = Some(disk),
            Err(e) => {
                *OPEN_FAILED.lock() = Some(e.clone());
                return Err(e);
            }
        }
    }
    match guard.as_mut() {
        Some(disk) => Ok(f(disk)),
        None => Err(BlkError::Protocol("disk missing")),
    }
}

impl Drop for VirtioBlk {
    fn drop(&mut self) {
        if self.dead {
            // mark_dead already reset the device and then either freed the
            // DMA areas (confirmed reset) or deliberately leaked them
            // (unconfirmed reset). Either way they are gone from here.
            return;
        }
        if !Self::reset_and_confirm(&self.common) {
            if let Some(area) = self.driver_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.device_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.req_buffer.take() {
                core::mem::forget(area);
            }
        }
    }
}

#[cfg(ktest)]
mod tests {
    use super::*;

    const PATTERN_ZERO: u8 = b'A';
    const PATTERN_ONE: u8 = b'B';
    const PREFILL: u8 = 0xc3;

    fn expect_pattern(disk: &mut VirtioBlk, sector: u64, pattern: u8) {
        let mut buf = [PREFILL; SECTOR_SIZE];
        if let Err(e) = disk.read_sector(sector, &mut buf) {
            panic!("read of sector {} failed: {:?}", sector, e);
        }
        for (i, byte) in buf.iter().enumerate() {
            if *byte != pattern {
                panic!(
                    "sector {} byte {} is {:#04x}, expected the test pattern {:#04x}",
                    sector, i, byte, pattern
                );
            }
        }
    }

    #[ktest]
    fn virtio_blk_reads_known_pattern() {
        with_disk(|disk| {
            expect_pattern(disk, 0, PATTERN_ZERO);
            expect_pattern(disk, 1, PATTERN_ONE);
        })
        .unwrap_or_else(|e| panic!("virtio-blk open failed: {:?}", e));
    }

    #[ktest]
    fn virtio_blk_rejects_out_of_range_sector() {
        with_disk(|disk| {
            let capacity = disk.capacity();
            let mut buf = [PREFILL; SECTOR_SIZE];
            match disk.read_sector(capacity, &mut buf) {
                Err(BlkError::OutOfRange) => {}
                Err(e) => panic!("expected OutOfRange, got {:?}", e),
                Ok(()) => panic!("out-of-range sector read succeeded"),
            }
        })
        .unwrap_or_else(|e| panic!("virtio-blk open failed: {:?}", e));
    }

    #[ktest]
    fn virtio_blk_repeated_reads_wrap_queue() {
        with_disk(|disk| {
            let reads = 2 * usize::from(disk.queue_size()) + 4;
            for i in 0..reads {
                let sector = (i % 2) as u64;
                let pattern = if i % 2 == 0 {
                    PATTERN_ZERO
                } else {
                    PATTERN_ONE
                };
                expect_pattern(disk, sector, pattern);
            }
        })
        .unwrap_or_else(|e| panic!("virtio-blk open failed: {:?}", e));
    }

    // The completion rules are pure logic and are tested directly.

    #[ktest]
    fn completion_accepts_a_valid_read() {
        assert!(check_completion(0, COMPLETION_LEN, 0).is_ok());
    }

    #[ktest]
    fn completion_rejects_bad_status() {
        assert!(check_completion(0, COMPLETION_LEN, 1).is_err());
        assert!(check_completion(0, COMPLETION_LEN, STATUS_UNSET).is_err());
    }

    #[ktest]
    fn completion_rejects_short_length() {
        assert!(check_completion(0, 0, 0).is_err());
        assert!(check_completion(0, SECTOR_SIZE as u32, 0).is_err());
        assert!(check_completion(0, COMPLETION_LEN + 1, 0).is_err());
    }

    // Which sectors the write tests use, and what they write there, is
    // defined once in test_disk_layout.rs, together with the expectations
    // of the host-side checker.
    use super::test_disk_layout as layout;

    // The block a test writes to `sector` when it writes it exactly once.
    fn single_block(sector: u64) -> [u8; SECTOR_SIZE] {
        core::array::from_fn(|i| layout::pattern_byte(sector, 0, i))
    }

    #[ktest]
    fn virtio_blk_write_read_round_trip() {
        match with_disk(|disk| {
            if disk.is_read_only() {
                panic!("test disk must be writable");
            }
            let sector = layout::ROUND_TRIP_SECTOR;
            let data = single_block(sector);
            disk.write_sector(sector, &data)?;
            if disk.flush_supported() {
                disk.flush()?;
            }
            let mut back = [PREFILL; SECTOR_SIZE];
            disk.read_sector(sector, &mut back)?;
            assert_eq!(back, data);
            Ok::<(), BlkError>(())
        }) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("write/read round trip failed: {:?}", e),
            Err(e) => panic!("virtio-blk open failed: {:?}", e),
        }
    }

    #[ktest]
    fn virtio_blk_write_leaves_neighbours_intact() {
        match with_disk(|disk| {
            // The write belongs to this test, so it checks the same thing
            // whichever order the tests run in.
            let sector = layout::NEIGHBOUR_TEST_SECTOR;
            let data = single_block(sector);
            disk.write_sector(sector, &data)?;
            expect_pattern(disk, 0, PATTERN_ZERO);
            expect_pattern(disk, 1, PATTERN_ONE);
            for neighbour in [sector - 1, sector + 1] {
                let mut buf = [PREFILL; SECTOR_SIZE];
                // The neighbours were never written, so they must still read
                // as all zeros from the fresh disk.
                disk.read_sector(neighbour, &mut buf)?;
                assert!(
                    buf.iter().all(|b| *b == 0),
                    "sector {} changed after a write to {}",
                    neighbour,
                    sector
                );
            }
            Ok::<(), BlkError>(())
        }) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("neighbour check failed: {:?}", e),
            Err(e) => panic!("virtio-blk open failed: {:?}", e),
        }
    }

    #[ktest]
    fn virtio_blk_rejects_out_of_range_write() {
        match with_disk(|disk| {
            let capacity = disk.capacity();
            let zeros = [0u8; SECTOR_SIZE];
            match disk.write_sector(capacity, &zeros) {
                Err(BlkError::OutOfRange) => {}
                Err(e) => panic!("expected OutOfRange, got {:?}", e),
                Ok(()) => panic!("out-of-range write succeeded"),
            }
            // The last sector is in range, and the refused request left the
            // driver usable.
            let last = capacity - 1;
            let data = single_block(last);
            disk.write_sector(last, &data)?;
            let mut back = [PREFILL; SECTOR_SIZE];
            disk.read_sector(last, &mut back)?;
            assert_eq!(back, data);
            Ok::<(), BlkError>(())
        }) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("out-of-range write check failed: {:?}", e),
            Err(e) => panic!("virtio-blk open failed: {:?}", e),
        }
    }

    #[ktest]
    fn virtio_blk_writable_check_is_pure() {
        // The QEMU test disk is writable, so a real read-only device cannot
        // be exercised here; the refusal rule is checked purely instead and
        // write_sector applies it before anything is submitted.
        assert!(check_writable(false).is_ok());
        assert!(matches!(check_writable(true), Err(BlkError::ReadOnly)));
    }

    #[ktest]
    fn virtio_blk_flush_check_is_pure() {
        // The test disk offers VIRTIO_BLK_F_FLUSH, so a device without it is
        // covered by this pure check of the refusal rule alone.
        assert!(check_flush_supported(true).is_ok());
        assert!(check_flush_supported(false).is_err());
    }

    #[ktest]
    fn virtio_blk_flush_completes() {
        match with_disk(|disk| {
            // Without the feature the request is not allowed (spec 5.2.5.1),
            // so the test needs a disk that offers it.
            assert!(disk.flush_supported(), "test disk must offer flush");
            disk.flush()?;
            Ok::<(), BlkError>(())
        }) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("flush failed: {:?}", e),
            Err(e) => panic!("virtio-blk open failed: {:?}", e),
        }
    }

    #[ktest]
    fn used_length_matches_request_type() {
        assert_eq!(expected_used_len(REQ_TYPE_IN), COMPLETION_LEN);
        assert_eq!(expected_used_len(REQ_TYPE_OUT), 1);
        assert_eq!(expected_used_len(REQ_TYPE_FLUSH), 1);
    }

    #[ktest]
    fn virtio_blk_mixed_io_wraps_queue_twice() {
        match with_disk(|disk| {
            // Each round writes both sectors and reads them back, four
            // requests in all, so the passes wrap the 16-entry queue five
            // times.
            for pass in 0..layout::MIX_PASSES {
                for sector in layout::MIX_SECTORS {
                    let block: [u8; SECTOR_SIZE] =
                        core::array::from_fn(|i| layout::pattern_byte(sector, pass, i));
                    disk.write_sector(sector, &block)?;
                }
                for sector in layout::MIX_SECTORS {
                    let mut back = [PREFILL; SECTOR_SIZE];
                    disk.read_sector(sector, &mut back)?;
                    for (i, byte) in back.iter().enumerate() {
                        assert_eq!(
                            *byte,
                            layout::pattern_byte(sector, pass, i),
                            "sector {} byte {} differs on pass {}",
                            sector,
                            i,
                            pass
                        );
                    }
                }
            }
            Ok::<(), BlkError>(())
        }) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("mixed io failed: {:?}", e),
            Err(e) => panic!("virtio-blk open failed: {:?}", e),
        }
    }

    // The sector choices live in test_disk_layout.rs. This test fails when
    // two tests claim the same sector, when a write reaches a sector that
    // must stay untouched, or when the checker's expectations cover anything
    // other than exactly the written sectors.
    #[ktest]
    fn disk_sectors_do_not_overlap() {
        // Any capacity above the sector numbers works; this is the size of
        // the disposable test disk.
        let capacity = 32768;
        let written = layout::written_sectors(capacity);
        for (i, sector) in written.iter().enumerate() {
            for other in &written[i + 1..] {
                assert_ne!(sector, other, "two tests write sector {}", sector);
            }
        }
        // The fixed pattern sectors and the neighbours under examination
        // must never be written.
        let protected = [
            layout::PATTERN_SECTORS[0],
            layout::PATTERN_SECTORS[1],
            layout::NEIGHBOUR_TEST_SECTOR - 1,
            layout::NEIGHBOUR_TEST_SECTOR + 1,
        ];
        for sector in protected {
            assert!(
                !written.contains(&sector),
                "sector {} must stay unwritten",
                sector
            );
        }
        for sector in 0..capacity {
            let mut block = [0u8; 0];
            assert_eq!(
                layout::expected_block(sector, capacity, &mut block),
                written.contains(&sector),
                "sector {}",
                sector
            );
        }
    }

    #[ktest]
    fn completion_rejects_wrong_id() {
        assert!(check_completion(1, COMPLETION_LEN, 0).is_err());
        assert!(check_completion(u32::MAX, COMPLETION_LEN, 0).is_err());
    }

    // A write or flush completes with only the status byte written, so its
    // used length is 1; anything else is a protocol error.
    #[ktest]
    fn write_completion_requires_status_only_length() {
        assert!(check_completion_with_len(0, 1, 0, 1).is_ok());
        assert!(check_completion_with_len(0, 513, 0, 1).is_err());
        assert!(check_completion_with_len(0, 0, 0, 1).is_err());
        assert!(check_completion_with_len(0, 1, 1, 1).is_err());
        assert!(check_completion_with_len(3, 1, 0, 1).is_err());
    }

    #[ktest]
    fn used_index_requires_exact_advance() {
        assert!(check_used_index(1, 1).is_ok());
        assert!(check_used_index(0xffff, 0xffff).is_ok());
        // A jump of two means a lost completion.
        assert!(check_used_index(2, 0).is_err());
        // A stale or repeated index means nothing new arrived.
        assert!(check_used_index(0, 1).is_err());
    }

    #[ktest]
    fn request_preparation_marks_status_byte() {
        let dma = match DmaCoherent::alloc(1, true) {
            Ok(d) => d,
            Err(e) => panic!("dma alloc failed: {:?}", e),
        };
        // Start from a cleared status byte, as after a prior request.
        {
            let mut w = dma.writer();
            w.skip(REQ_STATUS_OFFSET);
            if w.write_once::<u8>(&0).is_err() {
                panic!("failed to clear the status byte");
            }
        }
        if let Err(e) = VirtioBlk::fill_request_buffer(&dma, REQ_TYPE_IN, 7, None) {
            panic!("fill_request_buffer failed: {:?}", e);
        }
        let mut r = dma.reader();
        r.skip(REQ_STATUS_OFFSET);
        match r.read_once::<u8>() {
            Ok(STATUS_UNSET) => {}
            Ok(other) => panic!(
                "status byte is {:#04x}, expected {:#04x}",
                other, STATUS_UNSET
            ),
            Err(e) => panic!("status byte read failed: {:?}", e),
        }
    }

    #[ktest]
    fn flush_preparation_marks_its_status_byte() {
        let dma = match DmaCoherent::alloc(1, true) {
            Ok(d) => d,
            Err(e) => panic!("dma alloc failed: {:?}", e),
        };
        // Clear both places a status byte could sit, as after earlier
        // requests.
        for offset in [HEADER_SIZE, REQ_STATUS_OFFSET] {
            let mut w = dma.writer();
            w.skip(offset);
            if w.write_once::<u8>(&0).is_err() {
                panic!("failed to clear the byte at offset {}", offset);
            }
        }
        if let Err(e) = VirtioBlk::fill_request_buffer(&dma, REQ_TYPE_FLUSH, 0, None) {
            panic!("fill_request_buffer failed: {:?}", e);
        }
        // A flush carries no data (spec 5.2.6.1), so its status byte sits
        // right after the 16-byte header. This offset is the spec's, not the
        // driver's, so a wrong offset function cannot hide here.
        let mut r = dma.reader();
        r.skip(HEADER_SIZE);
        match r.read_once::<u8>() {
            Ok(STATUS_UNSET) => {}
            Ok(other) => panic!(
                "flush status byte is {:#04x}, expected {:#04x}",
                other, STATUS_UNSET
            ),
            Err(e) => panic!("flush status byte read failed: {:?}", e),
        }
    }

    #[ktest]
    fn reserved_capability_types_are_ignored() {
        assert!(!is_cap_type_used(0));
        assert!(!is_cap_type_used(6));
        assert!(!is_cap_type_used(7));
        assert!(!is_cap_type_used(10));
        assert!(is_cap_type_used(VIRTIO_CAP_COMMON_CFG));
        assert!(is_cap_type_used(VIRTIO_CAP_NOTIFY_CFG));
        assert!(is_cap_type_used(VIRTIO_CAP_DEVICE_CFG));
    }

    #[ktest]
    fn capability_validation_rejects_bad_input() {
        // A well formed capability passes.
        assert!(validate_capability(0x40, VIRTIO_CAP_COMMON_CFG, 16, 4, 0, 0x1000).is_ok());
        // Unaligned pointer.
        assert!(validate_capability(0x42, VIRTIO_CAP_COMMON_CFG, 16, 4, 0, 0x1000).is_err());
        // Inside the standard header.
        assert!(validate_capability(0x20, VIRTIO_CAP_COMMON_CFG, 16, 4, 0, 0x1000).is_err());
        // Extends past config space.
        assert!(validate_capability(0xf8, VIRTIO_CAP_COMMON_CFG, 16, 4, 0, 0x1000).is_err());
        // Length too small for the structure.
        assert!(validate_capability(0x40, VIRTIO_CAP_COMMON_CFG, 8, 4, 0, 0x1000).is_err());
        // Notify capability needs the multiplier bytes.
        assert!(validate_capability(0x40, VIRTIO_CAP_NOTIFY_CFG, 16, 4, 0, 0x1000).is_err());
        assert!(validate_capability(0x40, VIRTIO_CAP_NOTIFY_CFG, 20, 4, 0, 0x1000).is_ok());
        // BAR index past the six PCI BARs.
        assert!(validate_capability(0x40, VIRTIO_CAP_COMMON_CFG, 16, 6, 0, 0x1000).is_err());
        // The largest u32 extent still fits a u64, so only the mapping step
        // can overflow when it adds the BAR base.
        assert!(validate_capability(0x40, VIRTIO_CAP_COMMON_CFG, 16, 4, u32::MAX, 4).is_ok());
    }
}
