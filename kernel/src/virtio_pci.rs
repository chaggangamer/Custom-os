//! VirtIO over PCI, shared by the drivers in this kernel: finding a device
//! by its PCI id, reading its vendor capabilities, and driving the common
//! configuration registers (spec 4.1.2.2, 4.1.4, 4.1.5.3). PCI
//! configuration space is read through OSTD IoPort at 0xcf8/0xcfc and
//! device registers through OSTD IoMem. Every value that comes from a
//! device is treated as untrusted.

use ostd::arch::device::io_port::ReadWriteAccess;
use ostd::io::{IoMem, IoPort};
use ostd::mm::VmIoOnce;
use ostd::prelude::*;
use ostd::task::Task;
use ostd::timer::Jiffies;

const PCI_CONFIG_ADDRESS: u16 = 0xcf8;
const PCI_CONFIG_DATA: u16 = 0xcfc;
pub const PCI_COMMAND: u8 = 0x04;
const PCI_STATUS: u8 = 0x06;
const PCI_CAPABILITIES_PTR: u8 = 0x34;
const PCI_BAR0: u8 = 0x10;
pub const PCI_COMMAND_MEMORY: u32 = 1 << 1;
pub const PCI_COMMAND_MASTER: u32 = 1 << 2;
const PCI_STATUS_CAP_LIST: u32 = 1 << 4;
const PCI_CAP_VENDOR: u8 = 0x09;
const PCI_MAX_CAP_HOPS: usize = 48;
// Standard PCI config space is 256 bytes; capabilities live in the vendor
// defined area after the 64-byte header.
const PCI_CONFIG_SPACE_SIZE: usize = 256;
const PCI_BAR_COUNT: u8 = 6;
pub const VIRTIO_CAP_COMMON_CFG: u8 = 1;
pub const VIRTIO_CAP_NOTIFY_CFG: u8 = 2;
pub const VIRTIO_CAP_DEVICE_CFG: u8 = 4;
const VIRTIO_VENDOR_ID: u16 = 0x1af4;

// Common configuration registers, offsets follow the field order in spec
// 4.1.5.3. 64-bit fields are written as two 32-bit halves (spec 4.1.3.1).
pub const OFF_DEVICE_FEATURE_SELECT: usize = 0x00;
pub const OFF_DEVICE_FEATURE: usize = 0x04;
pub const OFF_DRIVER_FEATURE_SELECT: usize = 0x08;
pub const OFF_DRIVER_FEATURE: usize = 0x0c;
pub const OFF_DEVICE_STATUS: usize = 0x14;
pub const OFF_CONFIG_GENERATION: usize = 0x15;
pub const OFF_QUEUE_SELECT: usize = 0x16;
pub const OFF_QUEUE_SIZE: usize = 0x18;
pub const OFF_QUEUE_ENABLE: usize = 0x1c;
pub const OFF_QUEUE_NOTIFY_OFF: usize = 0x1e;
pub const OFF_QUEUE_DESC: usize = 0x20;
pub const OFF_QUEUE_DRIVER: usize = 0x28;
pub const OFF_QUEUE_DEVICE: usize = 0x30;

// Device status bits (spec 2.1).
pub const STATUS_ACKNOWLEDGE: u8 = 1;
pub const STATUS_DRIVER: u8 = 2;
pub const STATUS_DRIVER_OK: u8 = 4;
pub const STATUS_FEATURES_OK: u8 = 8;

// VIRTIO_F_VERSION_1 is feature bit 32 (spec section 6), seen as bit 0 of
// the selected upper feature word.
pub const FEATURE_VERSION_1: u32 = 1;

// Split ring descriptor flags (spec 2.7).
pub const DESC_FLAG_NEXT: u16 = 1;
pub const DESC_FLAG_WRITE: u16 = 2;
pub const DESC_SIZE: usize = 16;
// Maximum queue size the spec allows (spec 2.7 limits it to 32768).
pub const QUEUE_SIZE_MAX: u16 = 32768;
// Every poll runs against a two second deadline on the OSTD timer.
pub const MAX_POLL_JIFFIES: u64 = 2_000;
// Fallback bound for a timer that stops advancing entirely. A healthy guest
// completes each poll within a handful of timer ticks, far before a million
// task switches, so this cannot fire there; it only fires when nothing else
// can make progress. It is a backstop, not a calibrated measurement.
pub const MAX_POLL_YIELDS: usize = 1_000_000;
// The device configuration may change under us; retry the generation check a
// bounded number of times (spec 2.5.1).
pub const CONFIG_GENERATION_RETRIES: usize = 8;

/// Errors from scanning the PCI bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PciError {
    PortUnavailable,
    // No device with this PCI device id is on the bus; the payload is the
    // requested id, for the error message.
    NoVirtioDevice(u16),
}

/// Errors from the shared virtio-over-PCI transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Pci(PciError),
    CapabilityWalk(&'static str),
    Bar(&'static str),
    Map,
    Register,
    Timeout(&'static str),
}

/// The PCI Device ID of a modern virtio device: 0x1040 plus the Virtio
/// Device ID from section 5 (spec 4.1.2.2).
#[cfg_attr(not(ktest), allow(dead_code))]
pub fn modern_pci_device_id(virtio_device_id: u16) -> u16 {
    0x1040 + virtio_device_id
}

fn pci_config_address(bus: u8, device: u8, function: u8, offset: u8) -> u32 {
    0x8000_0000
        | (u32::from(bus) << 16)
        | (u32::from(device) << 11)
        | (u32::from(function) << 8)
        | u32::from(offset & 0xfc)
}

/// Scans the fixed PCI topology for a modern virtio device with the given
/// PCI device id. The loop is bounded by the 256x32x8 address space and
/// returns errors instead of hanging (spec 4.1.2.2).
pub fn find_virtio_device(pci_device_id: u16) -> Result<(u8, u8, u8, u16), TransportError> {
    let config_address = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_ADDRESS)
        .map_err(|_| TransportError::Pci(PciError::PortUnavailable))?;
    let config_data = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_DATA)
        .map_err(|_| TransportError::Pci(PciError::PortUnavailable))?;

    for bus in 0..=u8::MAX {
        for device in 0..32u8 {
            for function in 0..8u8 {
                config_address.write(pci_config_address(bus, device, function, 0));
                let id = config_data.read();
                if id as u16 != VIRTIO_VENDOR_ID {
                    continue;
                }
                let found = (id >> 16) as u16;
                if found == pci_device_id {
                    return Ok((bus, device, function, found));
                }
            }
        }
    }
    Err(TransportError::Pci(PciError::NoVirtioDevice(pci_device_id)))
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
) -> Result<(), TransportError> {
    // PCI capabilities are dword aligned (bits 1:0 of the pointer are
    // reserved and must be zero).
    if !ptr.is_multiple_of(4) {
        return Err(TransportError::CapabilityWalk(
            "capability pointer is unaligned",
        ));
    }
    if usize::from(ptr) < 0x40 {
        return Err(TransportError::CapabilityWalk(
            "capability pointer inside the standard header",
        ));
    }
    // The whole capability must fit inside config space.
    let end = usize::from(ptr).checked_add(usize::from(cap_len)).ok_or(
        TransportError::CapabilityWalk("capability length overflows"),
    )?;
    if end > PCI_CONFIG_SPACE_SIZE {
        return Err(TransportError::CapabilityWalk(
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
        return Err(TransportError::CapabilityWalk(
            "capability length too small",
        ));
    }
    if bar >= PCI_BAR_COUNT {
        return Err(TransportError::Bar("capability points past the BARs"));
    }
    // The declared extent must not overflow a u64 when added to a BAR base.
    let extent = u64::from(offset).checked_add(u64::from(length));
    if extent.is_none() {
        return Err(TransportError::CapabilityWalk(
            "capability extent overflows",
        ));
    }
    Ok(())
}

/// True for the three capability types the drivers consume. Reserved
/// values (spec 4.1.4) and known but unused structures are ignored.
fn is_cap_type_used(cfg_type: u8) -> bool {
    matches!(
        cfg_type,
        VIRTIO_CAP_COMMON_CFG | VIRTIO_CAP_NOTIFY_CFG | VIRTIO_CAP_DEVICE_CFG
    )
}

/// Holds the two PCI configuration ports for one device so config space can
/// be read and written without reacquiring them.
pub struct PciAccess {
    address_port: IoPort<u32, ReadWriteAccess>,
    data_port: IoPort<u32, ReadWriteAccess>,
    bus: u8,
    device: u8,
    function: u8,
}

impl PciAccess {
    pub fn open(bus: u8, device: u8, function: u8) -> Result<Self, TransportError> {
        let address_port = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_ADDRESS)
            .map_err(|_| TransportError::Pci(PciError::PortUnavailable))?;
        let data_port = IoPort::<u32, ReadWriteAccess>::acquire(PCI_CONFIG_DATA)
            .map_err(|_| TransportError::Pci(PciError::PortUnavailable))?;
        Ok(Self {
            address_port,
            data_port,
            bus,
            device,
            function,
        })
    }

    pub fn read_word(&self, offset: u8) -> u32 {
        self.address_port.write(pci_config_address(
            self.bus,
            self.device,
            self.function,
            offset,
        ));
        self.data_port.read()
    }

    pub fn write_word(&self, offset: u8, value: u32) {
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
pub struct VirtioCap {
    pub bar: u8,
    pub offset: u32,
    pub length: u32,
    // Only meaningful for the notify capability.
    pub multiplier: u32,
}

#[derive(Debug, Default)]
pub struct VirtioCaps {
    common: Option<VirtioCap>,
    notify: Option<VirtioCap>,
    device: Option<VirtioCap>,
}

impl VirtioCaps {
    pub fn common(&self) -> Result<&VirtioCap, TransportError> {
        self.common.as_ref().ok_or(TransportError::CapabilityWalk(
            "no common configuration capability",
        ))
    }

    pub fn notify(&self) -> Result<&VirtioCap, TransportError> {
        self.notify
            .as_ref()
            .ok_or(TransportError::CapabilityWalk("no notify capability"))
    }

    pub fn device(&self) -> Result<&VirtioCap, TransportError> {
        self.device.as_ref().ok_or(TransportError::CapabilityWalk(
            "no device configuration capability",
        ))
    }
}

impl PciAccess {
    /// Walks the vendor capability list. The walk is bounded by a hop limit
    /// and a visited set so a looping or malformed list fails instead of
    /// hanging (spec 4.1.4, 4.1.5.1.1). All pointer arithmetic uses checked
    /// operations on device-derived values.
    pub fn walk_caps(&self) -> Result<VirtioCaps, TransportError> {
        // The status register occupies the upper half of the dword at 0x04.
        let status_word = self.read_word(PCI_STATUS) >> 16;
        if status_word & PCI_STATUS_CAP_LIST == 0 {
            return Err(TransportError::CapabilityWalk(
                "device has no capability list",
            ));
        }
        // The capabilities pointer is the first byte of the dword at 0x34.
        let mut ptr = (self.read_word(PCI_CAPABILITIES_PTR) & 0xff) as u8;
        let mut seen = [0u8; PCI_MAX_CAP_HOPS];
        let mut caps = VirtioCaps::default();
        let mut hops = 0;
        while ptr != 0 {
            if ptr < 0x40 || hops >= PCI_MAX_CAP_HOPS {
                return Err(TransportError::CapabilityWalk(
                    "capability pointer out of range or too many hops",
                ));
            }
            // PCI capabilities are dword aligned; an unaligned pointer would
            // make the config reads below round down onto other registers.
            if !ptr.is_multiple_of(4) {
                return Err(TransportError::CapabilityWalk(
                    "capability pointer is unaligned",
                ));
            }
            if seen[..hops].contains(&ptr) {
                return Err(TransportError::CapabilityWalk("capability list loops"));
            }
            seen[hops] = ptr;
            hops += 1;

            let base = self.read_word(ptr);
            if base as u8 == PCI_CAP_VENDOR {
                let cfg_type = (base >> 24) as u8;
                let cap_len = ((base >> 16) & 0xff) as u8;
                // The capability's own length is checked before anything is
                // read past the header, so config-space access stays within
                // the 256-byte space even for a hostile pointer (offsets
                // wrap into other functions otherwise).
                let header_end = usize::from(ptr).checked_add(usize::from(cap_len)).ok_or(
                    TransportError::CapabilityWalk("capability length overflows"),
                )?;
                if header_end > PCI_CONFIG_SPACE_SIZE {
                    ptr = ((base >> 8) & 0xff) as u8;
                    continue;
                }
                // Offsets within the capability, checked because the pointer
                // is device-supplied.
                let offset_word_off = ptr
                    .checked_add(8)
                    .ok_or(TransportError::CapabilityWalk("offset overflows"))?;
                let length_word_off = ptr
                    .checked_add(12)
                    .ok_or(TransportError::CapabilityWalk("length overflows"))?;
                let offset = self.read_word(offset_word_off);
                let length = self.read_word(length_word_off);
                // The bar field is the first byte of the dword at ptr+4
                // (struct virtio_pci_cap, spec 4.1.4.1).
                let bar_word_off = ptr
                    .checked_add(4)
                    .ok_or(TransportError::CapabilityWalk("bar overflows"))?;
                let bar = self.read_word(bar_word_off) as u8;
                // Spec 4.1.4: reserved cfg_type values are ignored, and a
                // structure the driver cannot use is skipped rather than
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
                            .ok_or(TransportError::CapabilityWalk("multiplier overflows"))?,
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
    /// 64-bit BARs (spec 4.1.4.1 allows any BAR for a capability). An
    /// unimplemented or hostile BAR whose *combined* base is 0 is refused:
    /// no real device maps its registers at physical address 0, and mapping
    /// there would overlay low guest RAM. The check runs on the combined
    /// base because a legitimate 64-bit BAR can have a zero low word (its
    /// address lives entirely in the upper word).
    pub fn bar_base(&self, bar: u8) -> Result<u64, TransportError> {
        if bar >= PCI_BAR_COUNT {
            return Err(TransportError::Bar("bar index out of range"));
        }
        let low = self.read_word(PCI_BAR0 + 4 * bar);
        if low & 0x1 != 0 {
            return Err(TransportError::Bar("i/o space BAR not supported"));
        }
        // Bits 2:1 are the BAR type: 00 = 32-bit memory, 10 = 64-bit
        // memory, 01 = obsolete below-1 MiB decoding, 11 = reserved. The
        // last two are not memory mappings this driver can use.
        let bar_type = (low >> 1) & 0x3;
        if bar_type == 0x1 || bar_type == 0x3 {
            return Err(TransportError::Bar("BAR type is unsupported or reserved"));
        }
        let base = u64::from(low & 0xffff_fff0);
        if (low >> 1) & 0x3 == 0x2 {
            let upper = bar
                .checked_add(1)
                .ok_or(TransportError::Bar("BAR index overflow"))?;
            if upper >= PCI_BAR_COUNT {
                return Err(TransportError::Bar("64-bit BAR has no upper word"));
            }
            let high = u64::from(self.read_word(PCI_BAR0 + 4 * upper));
            let combined = base | (high << 32);
            if combined == 0 {
                return Err(TransportError::Bar("BAR decodes to address 0"));
            }
            Ok(combined)
        } else {
            if base == 0 {
                return Err(TransportError::Bar("BAR decodes to address 0"));
            }
            Ok(base)
        }
    }
}

/// The largest capability range these drivers will map. The register sets
/// in use are at most 0x38 (common config) and 136 bytes (input device
/// config); anything larger than this from a capability is refused.
pub(crate) const MAX_MAPPING_LENGTH: u32 = 64 * 1024;

/// Maps one capability's declared range inside its BAR.
///
/// BAR sizes are not probed: probing requires writing to the BAR registers
/// with decoding disabled, which these drivers do not do. The mapping is
/// bounded by `MAX_MAPPING_LENGTH`, the checks in `validate_capability`,
/// the nonzero-BAR rule in `bar_base`, and the OSTD I/O memory allocator
/// windows.
pub fn map_cap(pci: &PciAccess, cap: &VirtioCap, min_length: u32) -> Result<IoMem, TransportError> {
    if cap.length < min_length {
        return Err(TransportError::CapabilityWalk(
            "capability length too small",
        ));
    }
    if cap.length > MAX_MAPPING_LENGTH {
        return Err(TransportError::CapabilityWalk(
            "capability length is implausibly large",
        ));
    }
    let base = pci.bar_base(cap.bar)?;
    let start = base
        .checked_add(u64::from(cap.offset))
        .ok_or(TransportError::CapabilityWalk("mapping address overflows"))?;
    let end = start
        .checked_add(u64::from(cap.length))
        .ok_or(TransportError::CapabilityWalk("mapping end overflows"))?;
    if end > usize::MAX as u64 {
        return Err(TransportError::CapabilityWalk(
            "mapping does not fit the platform",
        ));
    }
    IoMem::acquire(start as usize..end as usize).map_err(|_| TransportError::Map)
}

pub fn deadline() -> Jiffies {
    let mut d = Jiffies::elapsed();
    d.add(MAX_POLL_JIFFIES);
    d
}

pub fn poll_expired(d: &Jiffies, yields: usize) -> bool {
    Jiffies::elapsed().as_u64() >= d.as_u64() || yields > MAX_POLL_YIELDS
}

pub fn set_status(common: &IoMem, status: u8) -> Result<(), TransportError> {
    common
        .write_once::<u8>(OFF_DEVICE_STATUS, &status)
        .map_err(|_| TransportError::Register)
}

/// Writes 0 to device_status and waits a bounded time for the device to
/// clear its status (spec 2.4.2).
pub fn reset_and_confirm(common: &IoMem) -> bool {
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

#[cfg(ktest)]
mod tests {
    use super::*;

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
