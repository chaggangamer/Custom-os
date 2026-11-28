//! A minimal read-only virtio block driver built on OSTD public safe APIs.
//!
//! PCI configuration space is read through OSTD IoPort, device registers
//! through OSTD IoMem, and every DMA buffer lives in DmaCoherent. The driver
//! follows the VirtIO 1.2 CSD01 rules recorded in docs/ai/DECISIONS.md and
//! treats every value that comes from the device as untrusted.
//!
//! The kernel currently only probes the disk at boot; the read path is
//! exercised by the ktest suite, so parts of this module are intentionally
//! unused outside tests.
#![cfg_attr(not(ktest), allow(dead_code))]

use core::sync::atomic::{Ordering, fence};

use ostd::arch::device::io_port::ReadWriteAccess;
use ostd::io::{IoMem, IoPort};
use ostd::mm::dma::DmaCoherent;
use ostd::mm::io::util::HasVmReaderWriter;
use ostd::mm::{HasPaddr, VmIo, VmIoOnce, VmReader, VmWriter};
use ostd::prelude::*;
use ostd::sync::Mutex;
use ostd::task::Task;
use ostd::timer::Jiffies;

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
const VIRTIO_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_CAP_DEVICE_CFG: u8 = 4;
const VIRTIO_VENDOR_ID: u16 = 0x1af4;
const VIRTIO_BLOCK_DEVICE_ID: u16 = 0x1042;
const PCI_BAR_COUNT: u8 = 6;

// Common configuration registers, offsets follow the field order in spec
// 4.1.5.3.
const OFF_DEVICE_FEATURE_SELECT: usize = 0x00;
const OFF_DEVICE_FEATURE: usize = 0x04;
const OFF_DRIVER_FEATURE_SELECT: usize = 0x08;
const OFF_DRIVER_FEATURE: usize = 0x0c;
const OFF_DEVICE_STATUS: usize = 0x14;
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
const STATUS_FAILED: u8 = 128;

// VIRTIO_F_VERSION_1 is feature bit 32 (spec section 6), seen as bit 0 of
// the selected upper feature word.
const FEATURE_VERSION_1: u32 = 1;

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
// Sanity bound for a notify capability extent.
const NOTIFY_EXTENT_MAX: u64 = 64 << 20;

// VIRTIO_BLK_T_IN (spec 5.2.6.1): read from the disk.
const REQ_TYPE_IN: u32 = 0;

/// Errors from scanning the PCI bus.
#[derive(Debug)]
pub enum PciError {
    PortUnavailable,
    NoVirtioBlockDevice,
}

/// Errors from opening or using the block device.
#[derive(Debug)]
pub enum BlkError {
    Pci(PciError),
    CapabilityWalk(&'static str),
    Bar(&'static str),
    Map,
    Register,
    Timeout(&'static str),
    Protocol(&'static str),
    OutOfRange,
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
    /// hanging (spec 4.1.4, 4.1.5.1.1).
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
            // Capabilities live after the standard 64-byte config header.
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
                let offset = self.read_word(ptr + 8);
                let length = self.read_word(ptr + 12);
                let multiplier = self.read_word(ptr + 16);
                // The bar field is the first byte of the dword at ptr+4
                // (struct virtio_pci_cap, spec 4.1.4.1).
                let bar_word = self.read_word(ptr + 4);
                let cap = VirtioCap {
                    bar: bar_word as u8,
                    offset,
                    length,
                    multiplier,
                };
                // bar, offset and length come from the device; check them
                // before any mapping decision.
                if cap.bar >= PCI_BAR_COUNT {
                    return Err(BlkError::Bar("capability points past the BARs"));
                }
                if u64::from(cap.offset) + u64::from(cap.length) > u64::from(u32::MAX) {
                    return Err(BlkError::CapabilityWalk("capability extent overflows"));
                }
                match cfg_type {
                    VIRTIO_CAP_COMMON_CFG => caps.common = Some(cap),
                    VIRTIO_CAP_NOTIFY_CFG => caps.notify = Some(cap),
                    VIRTIO_CAP_DEVICE_CFG => caps.device = Some(cap),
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
            if bar + 1 >= PCI_BAR_COUNT {
                return Err(BlkError::Bar("64-bit BAR has no upper word"));
            }
            let high = u64::from(self.read_word(PCI_BAR0 + 4 * bar + 4));
            Ok(base | (high << 32))
        } else {
            Ok(base)
        }
    }
}

/// Maps one capability's declared range inside its BAR. IoMem::acquire
/// rejects ranges outside the I/O memory allocator, so device-declared
/// extents stay bounded.
fn map_cap(pci: &PciAccess, cap: &VirtioCap, min_length: u32) -> Result<IoMem, BlkError> {
    if cap.length < min_length {
        return Err(BlkError::CapabilityWalk("capability length too small"));
    }
    let base = pci.bar_base(cap.bar)?;
    if base == 0 {
        return Err(BlkError::Bar("BAR base is zero"));
    }
    let start = (base + u64::from(cap.offset)) as usize;
    let end = start + cap.length as usize;
    match IoMem::acquire(start..end) {
        Ok(mem) => Ok(mem),
        Err(e) => {
            println!(
                "debug: map failed bar {} base {:#x} offset {:#x} length {:#x} err {:?}",
                cap.bar, base, cap.offset, cap.length, e
            );
            Err(BlkError::Map)
        }
    }
}

fn deadline() -> Jiffies {
    let mut d = Jiffies::elapsed();
    d.add(MAX_POLL_JIFFIES);
    d
}

fn set_status(common: &IoMem, status: u8) -> Result<(), BlkError> {
    common
        .write_once::<u8>(OFF_DEVICE_STATUS, &status)
        .map_err(|_| BlkError::Register)
}

fn poll_expired(d: &Jiffies) -> bool {
    Jiffies::elapsed().as_u64() >= d.as_u64()
}

/// A read-only virtio block device over PCI. One request at a time.
pub struct VirtioBlk {
    pci: PciAccess,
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
    dead: bool,
}

impl VirtioBlk {
    /// Finds the device, brings it through the spec init sequence and sets up
    /// queue 0. On failure the device is reset (bounded) and the queue DMA
    /// memory is only freed when the reset was confirmed.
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

        // Reset and wait for the device to acknowledge it (spec 2.4, 4.1.5.3).
        common
            .write_once::<u8>(OFF_DEVICE_STATUS, &0)
            .map_err(|_| BlkError::Register)?;
        let d = deadline();
        loop {
            let status: u8 = common
                .read_once(OFF_DEVICE_STATUS)
                .map_err(|_| BlkError::Register)?;
            if status == 0 {
                break;
            }
            if poll_expired(&d) {
                return Err(BlkError::Timeout("device reset"));
            }
            Task::yield_now();
        }

        set_status(&common, STATUS_ACKNOWLEDGE | STATUS_DRIVER)?;

        // Feature negotiation: accept only VIRTIO_F_VERSION_1 (spec 2.2.3,
        // section 6). A device that does not offer it is legacy and out of
        // scope here.
        common
            .write_once::<u32>(OFF_DEVICE_FEATURE_SELECT, &0)
            .map_err(|_| BlkError::Register)?;
        let _features_low: u32 = common
            .read_once(OFF_DEVICE_FEATURE)
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_DEVICE_FEATURE_SELECT, &1)
            .map_err(|_| BlkError::Register)?;
        let features_high: u32 = common
            .read_once(OFF_DEVICE_FEATURE)
            .map_err(|_| BlkError::Register)?;
        if features_high & FEATURE_VERSION_1 == 0 {
            let _ = common.write_once::<u8>(
                OFF_DEVICE_STATUS,
                &(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FAILED),
            );
            return Err(BlkError::Protocol(
                "device does not offer VIRTIO_F_VERSION_1",
            ));
        }
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE_SELECT, &0)
            .map_err(|_| BlkError::Register)?;
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE, &0)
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
            let _ = common.write_once::<u8>(
                OFF_DEVICE_STATUS,
                &(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FAILED),
            );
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
            let _ = common.write_once::<u8>(
                OFF_DEVICE_STATUS,
                &(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FAILED),
            );
            return Err(BlkError::Protocol("queue 0 size is unusable"));
        }
        let queue_size = max_size.min(QUEUE_SIZE_CAP);
        common
            .write_once::<u16>(OFF_QUEUE_SIZE, &queue_size)
            .map_err(|_| BlkError::Register)?;

        // DMA areas: descriptors and the available ring form the driver
        // area, the used ring lives in its own device area.
        let driver_area = DmaCoherent::alloc(1, true).map_err(|_| BlkError::Register)?;
        let device_area = DmaCoherent::alloc(1, true).map_err(|_| BlkError::Register)?;
        let req_buffer = DmaCoherent::alloc(1, true).map_err(|_| BlkError::Register)?;

        let desc_bytes = DESC_SIZE * queue_size as usize;
        let driver_base = u64::try_from(driver_area.paddr()).unwrap_or(u64::MAX);
        let device_base = u64::try_from(device_area.paddr()).unwrap_or(u64::MAX);
        let queue_setup = (|| -> Result<(), BlkError> {
            common
                .write_once::<u64>(OFF_QUEUE_DESC, &driver_base)
                .map_err(|_| BlkError::Register)?;
            common
                .write_once::<u64>(OFF_QUEUE_DRIVER, &(driver_base + desc_bytes as u64))
                .map_err(|_| BlkError::Register)?;
            common
                .write_once::<u64>(OFF_QUEUE_DEVICE, &device_base)
                .map_err(|_| BlkError::Register)?;
            Ok(())
        })();
        if let Err(e) = queue_setup {
            return Err(Self::abort_open(
                common,
                driver_area,
                device_area,
                req_buffer,
                e,
            ));
        }

        let notify_off: u16 = common
            .read_once(OFF_QUEUE_NOTIFY_OFF)
            .map_err(|_| BlkError::Register)?;
        let multiplier = notify_cap.multiplier;
        if multiplier != 0 && (!multiplier.is_power_of_two() || multiplier > 4096) {
            return Err(Self::abort_open(
                common,
                driver_area,
                device_area,
                req_buffer,
                BlkError::Protocol("notify multiplier is invalid"),
            ));
        }
        let extent =
            u64::from(notify_cap.offset) + (u64::from(notify_off) + 1) * u64::from(multiplier) + 2;
        if extent > NOTIFY_EXTENT_MAX {
            return Err(Self::abort_open(
                common,
                driver_area,
                device_area,
                req_buffer,
                BlkError::Protocol("notify extent is implausible"),
            ));
        }
        let notify_base = pci.bar_base(notify_cap.bar)?;
        if notify_base == 0 {
            return Err(Self::abort_open(
                common,
                driver_area,
                device_area,
                req_buffer,
                BlkError::Bar("notify BAR base is zero"),
            ));
        }
        let notify_start = (notify_base + u64::from(notify_cap.offset)) as usize;
        let notify_end = (notify_base + extent) as usize;
        let notify = match IoMem::acquire(notify_start..notify_end) {
            Ok(n) => n,
            Err(_) => {
                return Err(Self::abort_open(
                    common,
                    driver_area,
                    device_area,
                    req_buffer,
                    BlkError::Map,
                ));
            }
        };
        let notify_queue_offset = u64::from(notify_off) as usize * multiplier as usize;

        // Enable the queue, then mark the driver ready.
        if common.write_once::<u16>(OFF_QUEUE_ENABLE, &1).is_err() {
            return Err(Self::abort_open(
                common,
                driver_area,
                device_area,
                req_buffer,
                BlkError::Register,
            ));
        }
        set_status(
            &common,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        )?;

        let device_cfg = match map_cap(&pci, device_cap, 8) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                return Err(Self::abort_open(
                    common,
                    driver_area,
                    device_area,
                    req_buffer,
                    e,
                ));
            }
        };
        let capacity: u64 = match device_cfg.as_ref() {
            Some(cfg) => match cfg.read_val(0) {
                Ok(c) => c,
                Err(_) => {
                    return Err(Self::abort_open(
                        common,
                        driver_area,
                        device_area,
                        req_buffer,
                        BlkError::Register,
                    ));
                }
            },
            None => {
                return Err(Self::abort_open(
                    common,
                    driver_area,
                    device_area,
                    req_buffer,
                    BlkError::CapabilityWalk("device configuration missing"),
                ));
            }
        };
        if capacity == 0 || capacity > (1u64 << 48) {
            return Err(Self::abort_open(
                common,
                driver_area,
                device_area,
                req_buffer,
                BlkError::Protocol("disk capacity is implausible"),
            ));
        }

        Ok(Self {
            pci,
            common,
            notify,
            notify_queue_offset,
            queue_size,
            driver_area: Some(driver_area),
            device_area: Some(device_area),
            req_buffer: Some(req_buffer),
            desc_bytes,
            avail_idx: 0,
            last_used_idx: 0,
            capacity,
            dead: false,
        })
    }

    /// Aborts a half-finished open: reset the device with a bounded poll and
    /// free the DMA memory only when the reset was confirmed; otherwise leak
    /// it on purpose. Returns the original error.
    fn abort_open(
        common: IoMem,
        driver_area: DmaCoherent,
        device_area: DmaCoherent,
        req_buffer: DmaCoherent,
        error: BlkError,
    ) -> BlkError {
        if Self::reset_and_confirm(&common) {
            drop(driver_area);
            drop(device_area);
            drop(req_buffer);
        } else {
            core::mem::forget(driver_area);
            core::mem::forget(device_area);
            core::mem::forget(req_buffer);
        }
        drop(common);
        error
    }

    /// Writes 0 to device_status and waits a bounded time for the device to
    /// clear its status (spec 2.4.2).
    fn reset_and_confirm(common: &IoMem) -> bool {
        if common.write_once::<u8>(OFF_DEVICE_STATUS, &0).is_err() {
            return false;
        }
        let d = deadline();
        while !poll_expired(&d) {
            if let Ok(0) = common.read_once::<u8>(OFF_DEVICE_STATUS) {
                return true;
            }
            Task::yield_now();
        }
        false
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn queue_size(&self) -> u16 {
        self.queue_size
    }

    fn dma_ref(area: &Option<DmaCoherent>) -> Result<&DmaCoherent, BlkError> {
        area.as_ref().ok_or(BlkError::Protocol("driver is dead"))
    }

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

    /// Reads one 512-byte sector into `out`. Exactly one request is in
    /// flight; the reused descriptor triple 0,1,2 carries header, data and
    /// status.
    pub fn read_sector(
        &mut self,
        sector: u64,
        out: &mut [u8; SECTOR_SIZE],
    ) -> Result<(), BlkError> {
        if self.dead {
            return Err(BlkError::Protocol("driver is dead"));
        }
        if sector >= self.capacity {
            return Err(BlkError::OutOfRange);
        }
        let req = Self::dma_ref(&self.req_buffer)?;

        // Fill the request header (spec 5.2.6.1): type IN, reserved, sector.
        let mut header = [0u8; HEADER_SIZE];
        header[0..4].copy_from_slice(&REQ_TYPE_IN.to_le_bytes());
        header[8..16].copy_from_slice(&sector.to_le_bytes());
        {
            let mut w = req.writer();
            let copied = w.write(&mut VmReader::from(&header[..]));
            if copied != HEADER_SIZE {
                return Err(BlkError::Protocol("request header write was short"));
            }
        }

        // Chain: header (device reads), data (device writes), status
        // (device writes).
        let req_base = u64::try_from(req.paddr()).unwrap_or(u64::MAX);
        self.write_desc(0, req_base, HEADER_SIZE as u32, DESC_FLAG_NEXT, 1)?;
        self.write_desc(
            1,
            req_base + HEADER_SIZE as u64,
            SECTOR_SIZE as u32,
            DESC_FLAG_NEXT | DESC_FLAG_WRITE,
            2,
        )?;
        self.write_desc(
            2,
            req_base + (HEADER_SIZE + SECTOR_SIZE) as u64,
            1,
            DESC_FLAG_WRITE,
            0,
        )?;

        // Put the chain head in the available ring, publish the new index
        // behind a release fence, then notify (spec 2.7.13.2, 2.7.13.4).
        let driver = Self::dma_ref(&self.driver_area)?;
        let slot = (self.avail_idx % self.queue_size) as usize;
        let ring_off = self.desc_bytes + 4 + 2 * slot;
        {
            let mut w = driver.writer();
            w.skip(ring_off);
            w.write_val::<u16>(&0).map_err(|_| BlkError::Register)?;
        }
        fence(Ordering::Release);
        let new_avail_idx = self.avail_idx.wrapping_add(1);
        {
            let mut w = driver.writer();
            w.skip(self.desc_bytes + 2);
            w.write_val::<u16>(&new_avail_idx)
                .map_err(|_| BlkError::Register)?;
        }
        fence(Ordering::Release);
        self.notify
            .write_once::<u16>(self.notify_queue_offset, &0)
            .map_err(|_| BlkError::Register)?;
        self.avail_idx = new_avail_idx;

        // Poll the used ring with an acquire fence; the device writes used
        // entries after it is done with our buffers (spec 2.7.13).
        let device = Self::dma_ref(&self.device_area)?;
        let d = deadline();
        loop {
            fence(Ordering::Acquire);
            let mut r = device.reader();
            r.skip(2);
            let idx: u16 = r.read_val().map_err(|_| BlkError::Register)?;
            if idx != self.last_used_idx {
                break;
            }
            if poll_expired(&d) {
                self.mark_dead();
                return Err(BlkError::Timeout("used ring never advanced"));
            }
            Task::yield_now();
        }

        // Read and validate the used element; id and length come from the
        // device and are untrusted.
        fence(Ordering::Acquire);
        let elem_slot = (self.last_used_idx % self.queue_size) as usize;
        let mut r = device.reader();
        r.skip(4 + 8 * elem_slot);
        let id: u32 = r.read_val().map_err(|_| BlkError::Register)?;
        let len: u32 = r.read_val().map_err(|_| BlkError::Register)?;
        if id != 0 {
            self.mark_dead();
            return Err(BlkError::Protocol(
                "used ring id does not match the request",
            ));
        }
        if len as usize > SECTOR_SIZE + 1 {
            self.mark_dead();
            return Err(BlkError::Protocol("used ring length is implausible"));
        }

        // The status byte is the last byte of the request buffer (spec
        // 5.2.6.3): zero means success.
        fence(Ordering::Acquire);
        let mut rr = req.reader();
        rr.skip(HEADER_SIZE + SECTOR_SIZE);
        let status: u8 = rr.read_val().map_err(|_| BlkError::Register)?;
        if status != 0 {
            return Err(BlkError::Protocol("device reported an error status"));
        }

        // Copy the sector out of DMA memory.
        let mut rd = req.reader();
        rd.skip(HEADER_SIZE);
        rd.limit(SECTOR_SIZE);
        let mut w = VmWriter::from(&mut out[..]);
        let copied = rd.read(&mut w);
        if copied != SECTOR_SIZE {
            return Err(BlkError::Protocol("sector read was short"));
        }
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        Ok(())
    }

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
// lifetime of the kernel.
static DISK: Mutex<Option<VirtioBlk>> = Mutex::new(None);

/// Runs `f` with the block device, opening it on first use. A missing or
/// broken disk surfaces as an error; the caller decides whether to stop.
pub fn with_disk<R>(f: impl FnOnce(&mut VirtioBlk) -> R) -> Result<R, BlkError> {
    let mut guard = DISK.lock();
    if guard.is_none() {
        *guard = Some(VirtioBlk::open()?);
    }
    match guard.as_mut() {
        Some(disk) => Ok(f(disk)),
        None => Err(BlkError::Protocol("disk missing")),
    }
}

impl Drop for VirtioBlk {
    fn drop(&mut self) {
        if self.dead {
            // DMA memory was already freed or deliberately leaked in
            // mark_dead; nothing else to do.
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
    use ostd::sync::Mutex;

    const PATTERN_ZERO: u8 = b'A';
    const PATTERN_ONE: u8 = b'B';
    const PREFILL: u8 = 0xc3;

    // OSTD never recycles acquired MMIO ranges, and a block device belongs
    // to the kernel as a whole, so the tests share one driver instance.
    static DISK: Mutex<Option<VirtioBlk>> = Mutex::new(None);

    fn with_disk<R>(f: impl FnOnce(&mut VirtioBlk) -> R) -> R {
        let mut guard = DISK.lock();
        if guard.is_none() {
            match VirtioBlk::open() {
                Ok(disk) => *guard = Some(disk),
                Err(e) => panic!("virtio-blk open failed: {:?}", e),
            }
        }
        match guard.as_mut() {
            Some(disk) => f(disk),
            None => panic!("virtio-blk disk missing"),
        }
    }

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
        });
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
        });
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
        });
    }
}
