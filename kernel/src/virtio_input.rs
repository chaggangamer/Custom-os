//! A minimal virtio input (keyboard) driver built on OSTD public safe APIs.
//!
//! It follows VirtIO 1.2 CSD01 section 5.8: device id 18 (5.8.1), one
//! eventq carrying struct virtio_input_event (5.8.2, 5.8.6), configuration
//! queried through select/subsel with a size field (5.8.4, 5.8.5.1), and
//! receive buffers that must be device-writable and at least one event big
//! (5.8.6.1). The transport parts come from the shared virtio_pci module.
//!
//! An earlier session wrongly concluded that no virtio-input device could
//! be attached: it had tried the device name virtio-input-keyboard-pci and
//! filtered the device list for "input", while the emulated keyboard is
//! named virtio-keyboard-pci. That device exists and is attached in
//! kernel/OSDK.toml. Proven against it: discovery, configuration reads,
//! queue setup, buffer publication, and key delivery — scripts/
//! test-keyboard.sh injects the letter a through a QMP socket and the
//! kernel prints the key name it received.

use alloc::string::String;
use core::sync::atomic::{Ordering, fence};

use crate::virtio_pci::{
    DESC_FLAG_WRITE, DESC_SIZE, FEATURE_VERSION_1, MAX_MAPPING_LENGTH, OFF_DEVICE_FEATURE,
    OFF_DEVICE_FEATURE_SELECT, OFF_DRIVER_FEATURE, OFF_DRIVER_FEATURE_SELECT, OFF_QUEUE_DESC,
    OFF_QUEUE_DEVICE, OFF_QUEUE_DRIVER, OFF_QUEUE_ENABLE, OFF_QUEUE_NOTIFY_OFF, OFF_QUEUE_SELECT,
    OFF_QUEUE_SIZE, PciAccess, QUEUE_SIZE_MAX, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK, TransportError, find_virtio_device, map_cap, modern_pci_device_id,
    poll_expired, reset_and_confirm, set_status,
};
use ostd::io::IoMem;
use ostd::mm::dma::DmaCoherent;
use ostd::mm::io::util::HasVmReaderWriter;
use ostd::mm::{HasPaddr, VmIoOnce};
use ostd::prelude::*;
use ostd::sync::Mutex;
use ostd::task::Task;
use ostd::timer::Jiffies;

// Virtio Device ID 18 is the input device (spec 5.8.1); its modern PCI
// device id is 0x1052 (spec 4.1.2.2).
pub const VIRTIO_INPUT_DEVICE_ID: u16 = 18;

// Event types (spec 5.8.6: the fields follow the Linux evdev interface).
// Values from /usr/include/linux/input-event-codes.h (linux-libc-dev
// 6.8.0-151.151), the header the spec points at.
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;

// struct virtio_input_event { le16 type; le16 code; le32 value; } (5.8.6).
pub const EVENT_SIZE: usize = 8;
// Available-ring flag telling the device not to raise interrupts on
// used-buffer updates (spec 2.7.6); this driver polls.
pub const VIRTQ_AVAIL_F_NO_INTERRUPT: u16 = 1;
// Receive buffers kept on the eventq (5.8.6.1: the driver SHOULD keep the
// eventq populated). The device MAY drop events when none are available
// (5.8.6.2), so more buffers only reduce that risk.
pub const EVENT_COUNT: usize = 8;

// struct virtio_input_config: select, subsel, size, reserved[5], and a
// 128-byte union (spec 5.8.4).
pub const CONFIG_UNION_SIZE: usize = 128;
// Configuration select values (spec 5.8.4).
pub const CFG_ID_NAME: u8 = 0x01;
pub const CFG_EV_BITS: u8 = 0x11;
// Event type queried to learn whether keys are supported: EV_KEY.
pub const CFG_EV_KEY_SUBSEL: u8 = EV_KEY as u8;

// How long the boot demo waits for one key press before continuing on its
// own. One second keeps every normal run quick while leaving a wide window
// for the host to inject a key (the handshake script reacts to the
// waiting marker). The bound is a deadline plus the shared yield fallback.
const KEY_WAIT_JIFFIES: u64 = 1_000;

/// Errors from the input driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputError {
    Transport(TransportError),
    Protocol(&'static str),
}

/// One input event as the device wrote it (spec 5.8.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: u32,
}

impl InputEvent {
    /// Parses one event from its 8 little-endian bytes.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn from_le_bytes(bytes: &[u8; EVENT_SIZE]) -> InputEvent {
        InputEvent {
            ev_type: u16::from_le_bytes([bytes[0], bytes[1]]),
            code: u16::from_le_bytes([bytes[2], bytes[3]]),
            value: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }
}

/// What an event means for this driver. Unknown event types are reported,
/// never an error: the driver SHOULD ignore events it does not recognize
/// (spec 5.8.6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    // value 1 means pressed, 0 released, 2 autorepeat (Linux evdev rules).
    Key { code: u16, pressed: bool },
    Sync,
    Other(u16),
}

#[cfg_attr(not(ktest), allow(dead_code))]
pub fn classify(event: &InputEvent) -> EventKind {
    match event.ev_type {
        EV_KEY => EventKind::Key {
            code: event.code,
            pressed: event.value != 0,
        },
        EV_SYN => EventKind::Sync,
        other => EventKind::Other(other),
    }
}

/// A small name table for the boot demo: the digits, the letters, and a few
/// control keys. All codes are from /usr/include/linux/input-event-codes.h.
/// Codes without an entry are reported as numbers; a missing name is never
/// an error.
#[cfg_attr(not(ktest), allow(dead_code))]
pub fn key_name(code: u16) -> Option<&'static str> {
    match code {
        1 => Some("esc"),
        2..=11 => Some(match code {
            2 => "1",
            3 => "2",
            4 => "3",
            5 => "4",
            6 => "5",
            7 => "6",
            8 => "7",
            9 => "8",
            10 => "9",
            _ => "0",
        }),
        14 => Some("backspace"),
        15 => Some("tab"),
        16 => Some("q"),
        17 => Some("w"),
        18 => Some("e"),
        19 => Some("r"),
        20 => Some("t"),
        21 => Some("y"),
        22 => Some("u"),
        23 => Some("i"),
        24 => Some("o"),
        25 => Some("p"),
        28 => Some("enter"),
        29 => Some("leftctrl"),
        30 => Some("a"),
        31 => Some("s"),
        32 => Some("d"),
        33 => Some("f"),
        34 => Some("g"),
        35 => Some("h"),
        36 => Some("j"),
        37 => Some("k"),
        38 => Some("l"),
        42 => Some("leftshift"),
        44 => Some("z"),
        45 => Some("x"),
        46 => Some("c"),
        47 => Some("v"),
        48 => Some("b"),
        49 => Some("n"),
        50 => Some("m"),
        57 => Some("space"),
        103 => Some("up"),
        108 => Some("down"),
        _ => None,
    }
}

/// The size rule of a configuration reply: size 0 means the select/subsel
/// combination is not supported (spec 5.8.5.2); anything above the 128-byte
/// union cannot be a valid reply (spec 5.8.4). Some(n) is the number of
/// payload bytes to read.
#[cfg_attr(not(ktest), allow(dead_code))]
pub fn config_payload(size: u8) -> Result<Option<usize>, InputError> {
    match size {
        0 => Ok(None),
        s if usize::from(s) <= CONFIG_UNION_SIZE => Ok(Some(usize::from(s))),
        _ => Err(InputError::Protocol(
            "config size is larger than the config union",
        )),
    }
}

/// The device name from a ID_NAME reply. Strings carry no NUL terminator
/// (spec 5.8.4); bytes beyond `size` are ignored, and non-UTF8 bytes are
/// replaced rather than trusted.
#[cfg_attr(not(ktest), allow(dead_code))]
pub fn name_from_reply(
    size: u8,
    string: &[u8; CONFIG_UNION_SIZE],
) -> Result<Option<String>, InputError> {
    match config_payload(size)? {
        None => Ok(None),
        Some(n) => Ok(Some(String::from_utf8_lossy(&string[..n]).into_owned())),
    }
}

/// Writes descriptor `index`: one 8-byte event buffer at
/// `buffers_base + index * EVENT_SIZE`, device-writable, no next entry
/// (spec 5.8.6.1). Each field is written through its own fresh writer, so
/// every offset is absolute (the pattern virtio_blk.rs uses).
#[cfg_attr(not(ktest), allow(dead_code))]
fn write_event_descriptor(
    driver: &DmaCoherent,
    index: usize,
    buffers_base: u64,
) -> Result<(), InputError> {
    let mut w = driver.writer();
    w.skip(index * DESC_SIZE);
    w.write_val::<u64>(&(buffers_base + (index * EVENT_SIZE) as u64))
        .map_err(|_| InputError::Transport(TransportError::Register))?;
    w.write_val::<u32>(&(EVENT_SIZE as u32))
        .map_err(|_| InputError::Transport(TransportError::Register))?;
    w.write_val::<u16>(&DESC_FLAG_WRITE)
        .map_err(|_| InputError::Transport(TransportError::Register))?;
    w.write_val::<u16>(&0)
        .map_err(|_| InputError::Transport(TransportError::Register))?;
    Ok(())
}

/// Writes available ring entry `entry_slot`, which lives at
/// `desc_bytes + 4 + 2 * entry_slot`, with the head descriptor index.
#[cfg_attr(not(ktest), allow(dead_code))]
fn write_avail_entry(
    driver: &DmaCoherent,
    desc_bytes: usize,
    entry_slot: usize,
    head: u16,
) -> Result<(), InputError> {
    let mut w = driver.writer();
    w.skip(desc_bytes + 4 + 2 * entry_slot);
    w.write_once::<u16>(&head)
        .map_err(|_| InputError::Transport(TransportError::Register))?;
    Ok(())
}

/// Writes the available ring index, which lives at `desc_bytes + 2`.
#[cfg_attr(not(ktest), allow(dead_code))]
fn write_avail_index(driver: &DmaCoherent, desc_bytes: usize, idx: u16) -> Result<(), InputError> {
    let mut w = driver.writer();
    w.skip(desc_bytes + 2);
    w.write_once::<u16>(&idx)
        .map_err(|_| InputError::Transport(TransportError::Register))?;
    Ok(())
}

/// The used index may advance by at most the queue size — the number of
/// outstanding buffers — measured with wrapping subtraction, so a jump past
/// that (a device lie, or lost completions) is refused. A span of zero
/// means nothing completed; the caller treats that as no event.
#[cfg_attr(not(ktest), allow(dead_code))]
fn check_used_index_span(seen: u16, last_used_idx: u16, queue_size: u16) -> Result<(), InputError> {
    let span = seen.wrapping_sub(last_used_idx);
    if span > queue_size {
        return Err(InputError::Protocol(
            "used ring index jumped past the outstanding buffers",
        ));
    }
    Ok(())
}

/// Publishes every receive buffer once: descriptor per buffer, available
/// ring entry per buffer, then the NO_INTERRUPT flag and the available
/// index. A release fence sits between the entry writes and the index
/// write (spec 2.7.13.2).
#[cfg_attr(not(ktest), allow(dead_code))]
fn publish_receive_buffers(
    driver: &DmaCoherent,
    desc_bytes: usize,
    buffers_base: u64,
) -> Result<(), InputError> {
    for i in 0..EVENT_COUNT {
        write_event_descriptor(driver, i, buffers_base)?;
        write_avail_entry(driver, desc_bytes, i, i as u16)?;
    }
    // The device is told not to raise interrupts on used-buffer updates:
    // this driver polls (spec 2.7.6, VIRTQ_AVAIL_F_NO_INTERRUPT).
    {
        let mut w = driver.writer();
        w.skip(desc_bytes);
        w.write_once::<u16>(&VIRTQ_AVAIL_F_NO_INTERRUPT)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
    }
    fence(Ordering::Release);
    write_avail_index(driver, desc_bytes, EVENT_COUNT as u16)
}

/// Re-queues one buffer after its event was consumed: available ring entry,
/// then the available index (spec 2.7.13.2). A release fence sits between
/// the entry write and the index write.
#[cfg_attr(not(ktest), allow(dead_code))]
fn requeue_buffer(
    driver: &DmaCoherent,
    desc_bytes: usize,
    avail_slot: usize,
    head: u16,
    next_idx: u16,
) -> Result<(), InputError> {
    write_avail_entry(driver, desc_bytes, avail_slot, head)?;
    fence(Ordering::Release);
    write_avail_index(driver, desc_bytes, next_idx)
}

/// A virtio input device over PCI, polling only. Buffers are published on
/// the eventq and consumed from the used ring; the device is told not to
/// raise interrupts (VIRTQ_AVAIL_F_NO_INTERRUPT), so there are none.
#[cfg_attr(not(ktest), allow(dead_code))]
pub struct VirtioInput {
    common: IoMem,
    device_config: IoMem,
    notify: IoMem,
    notify_queue_offset: usize,
    queue_size: u16,
    // Descriptors and the available ring live in the driver area, the used
    // ring in the device area, the receive buffers in their own allocation.
    // The allocations are Options so a failed reset can deliberately leak
    // them instead of freeing memory the device may still be writing to.
    driver_area: Option<DmaCoherent>,
    device_area: Option<DmaCoherent>,
    event_buffers: Option<DmaCoherent>,
    desc_bytes: usize,
    avail_idx: u16,
    last_used_idx: u16,
    dead: bool,
}

/// Cleans up a half-finished open: reset the device with a bounded poll and
/// free the DMA memory only when the reset was confirmed; otherwise leak it
/// on purpose. Dropping the guard with all fields taken is a no-op.
struct OpenGuard {
    common: Option<IoMem>,
    driver_area: Option<DmaCoherent>,
    device_area: Option<DmaCoherent>,
    event_buffers: Option<DmaCoherent>,
}

impl OpenGuard {
    fn common(&self) -> Result<&IoMem, InputError> {
        self.common
            .as_ref()
            .ok_or(InputError::Protocol("guard common mapping missing"))
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let Some(common) = self.common.take() else {
            return;
        };
        let confirmed = reset_and_confirm(&common);
        let areas = [
            self.driver_area.take(),
            self.device_area.take(),
            self.event_buffers.take(),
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

impl VirtioInput {
    /// Finds the keyboard, brings it through the spec init sequence and
    /// populates the eventq (spec 5.8.5). Runs against the attached
    /// virtio-keyboard-pci in QEMU; the open test proves the config reads
    /// and the queue setup.
    pub fn open() -> Result<Self, InputError> {
        let pci_id = modern_pci_device_id(VIRTIO_INPUT_DEVICE_ID);
        let (bus, device, function, _) =
            find_virtio_device(pci_id).map_err(InputError::Transport)?;
        let pci = PciAccess::open(bus, device, function).map_err(InputError::Transport)?;

        // Enable memory space and bus mastering with a read-modify-write of
        // the command register only. The write is masked to the command
        // half: the upper half of this dword is the status register, and
        // blindly writing the read-back dword would clear its write-1-to-
        // clear bits.
        let command = pci.read_word(crate::virtio_pci::PCI_COMMAND);
        pci.write_word(
            crate::virtio_pci::PCI_COMMAND,
            (command & 0xffff)
                | crate::virtio_pci::PCI_COMMAND_MEMORY
                | crate::virtio_pci::PCI_COMMAND_MASTER,
        );

        let caps = pci.walk_caps().map_err(InputError::Transport)?;
        let common_cap = caps.common().map_err(InputError::Transport)?;
        let notify_cap = caps.notify().map_err(InputError::Transport)?;
        let device_cap = caps.device().map_err(InputError::Transport)?;

        // struct virtio_input_config is 136 bytes (spec 5.8.4).
        let common = map_cap(&pci, common_cap, 0x38).map_err(InputError::Transport)?;
        let device_config = map_cap(&pci, device_cap, 136).map_err(InputError::Transport)?;
        let mut guard = OpenGuard {
            common: Some(common),
            driver_area: None,
            device_area: None,
            event_buffers: None,
        };
        let common = guard.common()?.clone();

        // Reset and wait for the device to acknowledge it (spec 2.4,
        // 4.1.5.3); then ACKNOWLEDGE and DRIVER.
        if !reset_and_confirm(&common) {
            return Err(InputError::Transport(TransportError::Timeout(
                "device reset",
            )));
        }
        set_status(&common, STATUS_ACKNOWLEDGE | STATUS_DRIVER).map_err(InputError::Transport)?;

        // Feature negotiation (section 6): the input device has no feature
        // bits (spec 5.8.3), so only VIRTIO_F_VERSION_1 is accepted.
        common
            .write_once::<u32>(OFF_DEVICE_FEATURE_SELECT, &0)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let _features_low: u32 = common
            .read_once(OFF_DEVICE_FEATURE)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        common
            .write_once::<u32>(OFF_DEVICE_FEATURE_SELECT, &1)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let features_high: u32 = common
            .read_once(OFF_DEVICE_FEATURE)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        if features_high & FEATURE_VERSION_1 == 0 {
            return Err(InputError::Protocol(
                "device does not offer VIRTIO_F_VERSION_1",
            ));
        }
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE_SELECT, &1)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        common
            .write_once::<u32>(OFF_DRIVER_FEATURE, &FEATURE_VERSION_1)
            .map_err(|_| InputError::Transport(TransportError::Register))?;

        set_status(
            &common,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        )
        .map_err(InputError::Transport)?;
        let status: u8 = common
            .read_once(crate::virtio_pci::OFF_DEVICE_STATUS)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        if status & STATUS_FEATURES_OK == 0 {
            return Err(InputError::Protocol("device rejected the feature set"));
        }

        // Queue setup for the eventq (spec 5.8.2, 4.1.5.3, 2.7).
        common
            .write_once::<u16>(OFF_QUEUE_SELECT, &0)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let max_size: u16 = common
            .read_once(OFF_QUEUE_SIZE)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        if max_size == 0
            || !max_size.is_power_of_two()
            || max_size > QUEUE_SIZE_MAX
            || usize::from(max_size) < EVENT_COUNT
        {
            return Err(InputError::Protocol("eventq size is unusable"));
        }
        let queue_size = EVENT_COUNT as u16;
        common
            .write_once::<u16>(OFF_QUEUE_SIZE, &queue_size)
            .map_err(|_| InputError::Transport(TransportError::Register))?;

        guard.driver_area = Some(
            DmaCoherent::alloc(1, true)
                .map_err(|_| InputError::Protocol("DMA allocation failed"))?,
        );
        guard.device_area = Some(
            DmaCoherent::alloc(1, true)
                .map_err(|_| InputError::Protocol("DMA allocation failed"))?,
        );
        guard.event_buffers = Some(
            DmaCoherent::alloc(1, true)
                .map_err(|_| InputError::Protocol("DMA allocation failed"))?,
        );
        let driver_area = guard
            .driver_area
            .as_ref()
            .ok_or(InputError::Protocol("driver area missing"))?;
        let device_area = guard
            .device_area
            .as_ref()
            .ok_or(InputError::Protocol("device area missing"))?;
        let event_buffers = guard
            .event_buffers
            .as_ref()
            .ok_or(InputError::Protocol("event buffers missing"))?;

        let desc_bytes = DESC_SIZE * queue_size as usize;
        let driver_base = u64::try_from(driver_area.paddr())
            .map_err(|_| InputError::Protocol("DMA address does not fit 64 bits"))?;
        let device_base = u64::try_from(device_area.paddr())
            .map_err(|_| InputError::Protocol("DMA address does not fit 64 bits"))?;
        // 64-bit fields are written as low half then high half with 32-bit
        // accesses (spec 4.1.3.1).
        for (offset, value) in [
            (OFF_QUEUE_DESC, driver_base),
            (OFF_QUEUE_DRIVER, driver_base + desc_bytes as u64),
            (OFF_QUEUE_DEVICE, device_base),
        ] {
            common
                .write_once::<u32>(offset, &(value as u32))
                .map_err(|_| InputError::Transport(TransportError::Register))?;
            common
                .write_once::<u32>(offset + 4, &((value >> 32) as u32))
                .map_err(|_| InputError::Transport(TransportError::Register))?;
        }

        let notify_off: u16 = common
            .read_once(OFF_QUEUE_NOTIFY_OFF)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let multiplier = notify_cap.multiplier;
        if multiplier != 0 && (!multiplier.is_power_of_two() || multiplier > 4096) {
            return Err(InputError::Protocol("notify multiplier is invalid"));
        }
        // The notify window this queue needs must fit the capability length
        // (spec 4.1.4.4: cap.length >= queue_notify_off * multiplier + 2).
        let needed = u64::from(notify_off) * u64::from(multiplier) + 2;
        if u64::from(notify_cap.length) < needed {
            return Err(InputError::Transport(TransportError::CapabilityWalk(
                "notify capability is too short for this queue",
            )));
        }
        // The window is a device-supplied mapping like any other, so it
        // obeys the same cap as map_cap: refuse to map more than
        // MAX_MAPPING_LENGTH even when the capability declares it.
        if needed > u64::from(MAX_MAPPING_LENGTH) {
            return Err(InputError::Transport(TransportError::CapabilityWalk(
                "notify window is implausibly large",
            )));
        }
        let notify_base = pci
            .bar_base(notify_cap.bar)
            .map_err(InputError::Transport)?;
        let notify_start = notify_base
            .checked_add(u64::from(notify_cap.offset))
            .ok_or(InputError::Transport(TransportError::CapabilityWalk(
                "notify mapping overflows",
            )))?;
        let notify_end = notify_start
            .checked_add(needed)
            .ok_or(InputError::Transport(TransportError::CapabilityWalk(
                "notify mapping overflows",
            )))?;
        let notify = ostd::io::IoMem::acquire(notify_start as usize..notify_end as usize)
            .map_err(|_| InputError::Transport(TransportError::Map))?;
        let notify_queue_offset = u64::from(notify_off) as usize * multiplier as usize;

        // Enable the queue, then mark the driver ready.
        common
            .write_once::<u16>(OFF_QUEUE_ENABLE, &1)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        set_status(
            &common,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        )
        .map_err(InputError::Transport)?;

        // Publish every receive buffer once: each event is its own
        // single-descriptor chain, device-writable (spec 5.8.6.1).
        let buffers_base = u64::try_from(event_buffers.paddr())
            .map_err(|_| InputError::Protocol("DMA address does not fit 64 bits"))?;
        publish_receive_buffers(driver_area, desc_bytes, buffers_base)?;
        fence(Ordering::Release);
        notify
            .write_once::<u16>(notify_queue_offset, &0)
            .map_err(|_| InputError::Transport(TransportError::Register))?;

        let (driver_area, device_area, event_buffers) = (
            guard.driver_area.take(),
            guard.device_area.take(),
            guard.event_buffers.take(),
        );
        let common = guard
            .common
            .take()
            .ok_or(InputError::Protocol("guard common mapping missing"))?;
        Ok(Self {
            common,
            device_config,
            notify,
            notify_queue_offset,
            queue_size,
            driver_area,
            device_area,
            event_buffers,
            desc_bytes,
            avail_idx: EVENT_COUNT as u16,
            last_used_idx: 0,
            dead: false,
        })
    }

    /// Reads the device name through the configuration space (spec 5.8.4,
    /// 5.8.5.1): select then subsel are written, nothing else. Proven
    /// against the attached device by the open test.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn device_name(&mut self) -> Result<Option<String>, InputError> {
        if self.dead {
            return Err(InputError::Protocol("driver is dead"));
        }
        self.device_config
            .write_once::<u8>(0, &CFG_ID_NAME)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        self.device_config
            .write_once::<u8>(1, &0)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let size: u8 = self
            .device_config
            .read_once(2)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let mut string = [0u8; CONFIG_UNION_SIZE];
        if let Some(n) = config_payload(size)? {
            for (i, slot) in string.iter_mut().enumerate().take(n) {
                *slot = self
                    .device_config
                    .read_once(8 + i)
                    .map_err(|_| InputError::Transport(TransportError::Register))?;
            }
        }
        name_from_reply(size, &string)
    }

    /// True when the device reports key events in its EV_BITS reply. With
    /// select=EV_BITS, subsel=EV_KEY, a non-zero size means the event type
    /// is supported (spec 5.8.4); the union then holds a bitmap of
    /// supported key *codes*, so the bitmap itself says nothing about
    /// whether the type exists. The config is static in practice, so no
    /// config_generation retry is taken here (unlike the block driver's
    /// 64-bit capacity read). Proven against the attached device by the
    /// open test.
    #[cfg_attr(not(ktest), allow(dead_code))]
    pub fn keys_supported(&mut self) -> Result<bool, InputError> {
        if self.dead {
            return Err(InputError::Protocol("driver is dead"));
        }
        self.device_config
            .write_once::<u8>(0, &CFG_EV_BITS)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        self.device_config
            .write_once::<u8>(1, &CFG_EV_KEY_SUBSEL)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let size: u8 = self
            .device_config
            .read_once(2)
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        Ok(size != 0)
    }

    fn dma_ref(area: &Option<DmaCoherent>) -> Result<&DmaCoherent, InputError> {
        area.as_ref().ok_or(InputError::Protocol("driver is dead"))
    }

    /// Reads used.idx from the device area without touching anything else.
    /// The Acquire ordering for the reads that follow is taken by the fence
    /// in poll(), after this index is compared.
    fn used_index(device: &DmaCoherent) -> Result<u16, InputError> {
        let mut r = device.reader();
        r.skip(2);
        r.read_once()
            .map_err(|_| InputError::Transport(TransportError::Register))
    }

    /// Consumes exactly one completed entry per call and returns that
    /// event, whatever its kind. The caller loops; the device may complete
    /// several buffers between two polls (press, release and EV_SYN arrive
    /// as separate buffers), so the used index may advance by more than
    /// one — but never by more than the queue size, else the driver is
    /// dead. Each used id must be one of the published buffers and each
    /// used length exactly one event. Any failure marks the driver dead.
    /// The notification is the caller's job, after the fence below.
    pub fn poll(&mut self) -> Result<Option<InputEvent>, InputError> {
        if self.dead {
            return Err(InputError::Protocol("driver is dead"));
        }
        let device = match Self::dma_ref(&self.device_area) {
            Ok(device) => device,
            Err(e) => {
                self.mark_dead();
                return Err(e);
            }
        };
        let seen = match Self::used_index(device) {
            Ok(seen) => seen,
            Err(e) => {
                self.mark_dead();
                return Err(e);
            }
        };
        if seen == self.last_used_idx {
            return Ok(None);
        }
        if let Err(e) = check_used_index_span(seen, self.last_used_idx, self.queue_size) {
            self.mark_dead();
            return Err(e);
        }
        fence(Ordering::Acquire);
        let driver = match Self::dma_ref(&self.driver_area) {
            Ok(driver) => driver,
            Err(e) => {
                self.mark_dead();
                return Err(e);
            }
        };
        let buffers = match Self::dma_ref(&self.event_buffers) {
            Ok(buffers) => buffers,
            Err(e) => {
                self.mark_dead();
                return Err(e);
            }
        };
        let consumed = Self::consume_one(
            driver,
            device,
            buffers,
            self.desc_bytes,
            self.queue_size,
            self.last_used_idx,
            self.avail_idx,
        );
        let (event, avail_idx, last_used_idx) = match consumed {
            Ok(ok) => ok,
            Err(e) => {
                self.mark_dead();
                return Err(e);
            }
        };
        fence(Ordering::Release);
        // The value written to the notify register is the virtqueue index
        // (spec 4.1.5.2: in the trivial case queue_notify_data equals the
        // virtqueue number, and this driver uses queue 0) — not the
        // available ring index. QEMU's modern transport selects the queue
        // by offset and ignores the value.
        if self
            .notify
            .write_once::<u16>(self.notify_queue_offset, &0)
            .is_err()
        {
            self.mark_dead();
            return Err(InputError::Transport(TransportError::Register));
        }
        self.avail_idx = avail_idx;
        self.last_used_idx = last_used_idx;
        Ok(Some(event))
    }

    /// Consumes the completed entry at `last_used_idx` from the given rings
    /// and returns the event plus the advanced counters. Works on plain
    /// buffers — no device state, no notification — so the ordering logic is
    /// testable without hardware. The used id must be one of the published
    /// buffers and the used length exactly one event. A re-queue failure is
    /// returned to the caller, which marks the driver dead.
    #[cfg_attr(not(ktest), allow(dead_code))]
    fn consume_one(
        driver: &DmaCoherent,
        device: &DmaCoherent,
        buffers: &DmaCoherent,
        desc_bytes: usize,
        queue_size: u16,
        last_used_idx: u16,
        avail_idx: u16,
    ) -> Result<(InputEvent, u16, u16), InputError> {
        let elem_slot = (last_used_idx % queue_size) as usize;
        let mut r = device.reader();
        r.skip(4 + 8 * elem_slot);
        let id: u32 = r
            .read_once()
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let len: u32 = r
            .read_once()
            .map_err(|_| InputError::Transport(TransportError::Register))?;
        let id =
            usize::try_from(id).map_err(|_| InputError::Protocol("used id is out of range"))?;
        if id >= EVENT_COUNT {
            return Err(InputError::Protocol("used id is not a published buffer"));
        }
        if len as usize != EVENT_SIZE {
            return Err(InputError::Protocol("used length is not one event"));
        }
        let mut bytes = [0u8; EVENT_SIZE];
        let mut r = buffers.reader();
        r.skip(id * EVENT_SIZE);
        let copied = {
            let mut w = ostd::mm::VmWriter::from(&mut bytes[..]);
            r.read(&mut w)
        };
        if copied != EVENT_SIZE {
            return Err(InputError::Protocol("event read was short"));
        }
        let event = InputEvent::from_le_bytes(&bytes);

        // Re-queue this buffer: avail ring entry, then the index (spec
        // 2.7.13.2).
        let avail_slot = (avail_idx % queue_size) as usize;
        requeue_buffer(
            driver,
            desc_bytes,
            avail_slot,
            id as u16,
            avail_idx.wrapping_add(1),
        )?;
        Ok((
            event,
            avail_idx.wrapping_add(1),
            last_used_idx.wrapping_add(1),
        ))
    }

    /// Waits a bounded time (one second, with the shared yield fallback)
    /// for one pressed key and returns it. poll() delivers one event per
    /// call, whatever its kind; releases, SYN and unknown events are simply
    /// not returned by this loop. The bound means the caller always gets an
    /// answer. Runs at every boot; the injected-key path is proven by the
    /// QMP handshake.
    pub fn wait_for_key_press(&mut self) -> Result<Option<InputEvent>, InputError> {
        let mut deadline = Jiffies::elapsed();
        deadline.add(KEY_WAIT_JIFFIES);
        let mut yields = 0usize;
        loop {
            if let Some(event) = self.poll()?
                && let EventKind::Key {
                    code,
                    pressed: true,
                } = classify(&event)
            {
                return Ok(Some(InputEvent {
                    ev_type: EV_KEY,
                    code,
                    value: 1,
                }));
            }
            if poll_expired(&deadline, yields) {
                return Ok(None);
            }
            yields += 1;
            Task::yield_now();
        }
    }

    fn mark_dead(&mut self) {
        // Reset with a bounded poll; only free DMA memory when the reset was
        // confirmed, otherwise forget it so it stays allocated.
        if !reset_and_confirm(&self.common) {
            if let Some(area) = self.driver_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.device_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.event_buffers.take() {
                core::mem::forget(area);
            }
        }
        self.dead = true;
    }
}

// OSTD never recycles acquired MMIO ranges, and an input device belongs to
// the kernel as a whole, so the driver is opened once and kept for the
// lifetime of the kernel. A failed open consumes MMIO ranges too, so the
// first failure is remembered and never retried.
static KEYBOARD: Mutex<Option<VirtioInput>> = Mutex::new(None);
static OPEN_FAILED: Mutex<Option<InputError>> = Mutex::new(None);

/// Runs `f` with the keyboard, opening it on first use. A missing keyboard
/// surfaces as an error and is remembered without retrying. The demo calls
/// this at every boot; the open test and the QMP handshake prove it against
/// the attached device. Not reentrant: `f` must not call `with_keyboard`
/// again — the mutex is not reentrant and would deadlock.
pub fn with_keyboard<R>(f: impl FnOnce(&mut VirtioInput) -> R) -> Result<R, InputError> {
    let mut guard = KEYBOARD.lock();
    if guard.is_none() {
        let failed = OPEN_FAILED.lock();
        if let Some(e) = failed.as_ref() {
            return Err(e.clone());
        }
        drop(failed);
        match VirtioInput::open() {
            Ok(keyboard) => *guard = Some(keyboard),
            Err(e) => {
                *OPEN_FAILED.lock() = Some(e.clone());
                return Err(e);
            }
        }
    }
    match guard.as_mut() {
        Some(keyboard) => Ok(f(keyboard)),
        None => Err(InputError::Protocol("keyboard missing")),
    }
}

impl Drop for VirtioInput {
    fn drop(&mut self) {
        if self.dead {
            // mark_dead already reset the device and then either freed the
            // DMA areas (confirmed reset) or deliberately leaked them
            // (unconfirmed reset). Either way they are gone from here.
            return;
        }
        if !reset_and_confirm(&self.common) {
            if let Some(area) = self.driver_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.device_area.take() {
                core::mem::forget(area);
            }
            if let Some(area) = self.event_buffers.take() {
                core::mem::forget(area);
            }
        }
    }
}

#[cfg(ktest)]
mod tests {
    use super::*;
    use crate::virtio_pci::PciError;

    // The event an injection would produce for the letter a: EV_KEY,
    // KEY_A (30), pressed (Linux input-event-codes.h).
    fn key_a_down() -> [u8; EVENT_SIZE] {
        let mut bytes = [0u8; EVENT_SIZE];
        bytes[0..2].copy_from_slice(&EV_KEY.to_le_bytes());
        bytes[2..4].copy_from_slice(&30u16.to_le_bytes());
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes
    }

    #[ktest]
    fn input_event_parses_little_endian_fields() {
        let event = InputEvent::from_le_bytes(&key_a_down());
        assert_eq!(event.ev_type, EV_KEY);
        assert_eq!(event.code, 30);
        assert_eq!(event.value, 1);
    }

    #[ktest]
    fn input_event_classification() {
        let down = classify(&InputEvent::from_le_bytes(&key_a_down()));
        assert_eq!(
            down,
            EventKind::Key {
                code: 30,
                pressed: true
            }
        );

        let mut released = key_a_down();
        released[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            classify(&InputEvent::from_le_bytes(&released)),
            EventKind::Key {
                code: 30,
                pressed: false
            }
        );

        let mut sync = [0u8; EVENT_SIZE];
        sync[0..2].copy_from_slice(&EV_SYN.to_le_bytes());
        assert_eq!(classify(&InputEvent::from_le_bytes(&sync)), EventKind::Sync);
    }

    #[ktest]
    fn input_unknown_event_type_is_reported_not_rejected() {
        // spec 5.8.6.1: the driver SHOULD ignore events it does not
        // recognize; classification never fails.
        let mut bytes = [0u8; EVENT_SIZE];
        bytes[0..2].copy_from_slice(&0x99u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&7u16.to_le_bytes());
        assert_eq!(
            classify(&InputEvent::from_le_bytes(&bytes)),
            EventKind::Other(0x99)
        );
    }

    #[ktest]
    fn input_key_names_cover_the_mapped_set_and_none_beyond() {
        assert_eq!(key_name(30), Some("a"));
        assert_eq!(key_name(1), Some("esc"));
        assert_eq!(key_name(28), Some("enter"));
        assert_eq!(key_name(11), Some("0"));
        assert_eq!(key_name(103), Some("up"));
        // Codes outside the small table are reported as numbers by the
        // caller; the lookup itself stays None without failing.
        assert_eq!(key_name(30_000), None);
    }

    #[ktest]
    fn input_config_size_rules() {
        // size 0: the combination is not supported (spec 5.8.5.2).
        assert_eq!(config_payload(0).unwrap(), None);
        // Within the union: readable.
        assert_eq!(config_payload(6).unwrap(), Some(6));
        assert_eq!(config_payload(128).unwrap(), Some(128));
        // Past the 128-byte union: a protocol error.
        assert!(config_payload(129).is_err());
    }

    #[ktest]
    fn input_name_reply_rules() {
        let mut string = [0u8; CONFIG_UNION_SIZE];
        string[..6].copy_from_slice(b"virtio");
        // Six bytes of name.
        assert_eq!(
            name_from_reply(6, &string).unwrap(),
            Some(String::from("virtio"))
        );
        // size 0: no name (spec 5.8.5.2).
        assert_eq!(name_from_reply(0, &string).unwrap(), None);
        // Past the union: protocol error.
        assert!(name_from_reply(200, &string).is_err());
    }

    #[ktest]
    fn virtio_input_scan_finds_the_keyboard() {
        // virtio-keyboard-pci is attached in kernel/OSDK.toml; the bounded
        // scan must find it as PCI device id 0x1040 + 18 = 0x1052. The scan
        // acquires and releases the PCI ports, so it does not depend on the
        // order the tests run in.
        match find_virtio_device(modern_pci_device_id(VIRTIO_INPUT_DEVICE_ID)) {
            Ok((_, _, _, device_id)) => assert_eq!(device_id, 0x1052),
            other => panic!("expected the keyboard on the bus, got {:?}", other),
        }
    }

    #[ktest]
    fn virtio_input_scan_reports_missing_devices_too() {
        // The missing-device path stays checkable purely: no virtio network
        // card (Virtio Device ID 1) is attached in OSDK.toml, so the scan
        // for PCI id 0x1041 must come back empty.
        match find_virtio_device(modern_pci_device_id(1)) {
            Err(TransportError::Pci(PciError::NoVirtioDevice(id))) => assert_eq!(id, 0x1041),
            other => panic!("expected no network card, got {:?}", other),
        }
    }

    #[ktest]
    fn virtio_input_open_sets_up_eventq_and_reads_config() {
        // The real device: open() runs the full init sequence and the
        // configuration reads answer through the config space. The
        // singleton is reused, so this does not depend on the order the
        // tests run in.
        match with_keyboard(|keyboard| {
            let name = keyboard.device_name()?;
            let keys = keyboard.keys_supported()?;
            Ok::<(Option<String>, bool), InputError>((name, keys))
        }) {
            Ok(Ok((name, keys))) => {
                assert!(name.is_some(), "keyboard has no name");
                assert!(keys, "device does not report key events");
            }
            other => panic!("keyboard open failed: {:?}", other),
        }
    }

    #[ktest]
    fn input_used_index_span_rules() {
        // The used index may advance by up to the queue size (the number of
        // outstanding buffers); anything further is a device lie.
        let queue = EVENT_COUNT as u16;
        assert!(check_used_index_span(0, 0, queue).is_ok(), "equal");
        assert!(check_used_index_span(1, 0, queue).is_ok(), "one ahead");
        assert!(
            check_used_index_span(queue, 0, queue).is_ok(),
            "queue ahead"
        );
        assert!(
            check_used_index_span(queue + 1, 0, queue).is_err(),
            "one more than the queue size"
        );
        // Wraparound across 0xffff: last 0xfffe, seen 0x0001 is a span of 3.
        assert!(check_used_index_span(1, 0xfffe, queue).is_ok(), "wrap ok");
        assert!(check_used_index_span(0, 0xffff, queue).is_ok(), "wrap 1");
    }

    #[ktest]
    fn input_poll_consumes_entries_in_order() {
        // The ordering logic runs on its own plain buffers: press a, release
        // a, press b as three completed entries, consumed one per call in
        // order. The keyboard singleton and the real device are not touched.
        let driver = DmaCoherent::alloc(1, true).unwrap();
        let device = DmaCoherent::alloc(1, true).unwrap();
        let buffers = DmaCoherent::alloc(1, true).unwrap();
        let desc_bytes = layout_desc_bytes();
        let queue_size = EVENT_COUNT as u16;
        // Publish: descriptor i -> buffer i, avail entry i = i, index = 8.
        for i in 0..EVENT_COUNT {
            write_event_descriptor(&driver, i, 0x0000_2000).unwrap();
            write_avail_entry(&driver, desc_bytes, i, i as u16).unwrap();
        }
        write_avail_index(&driver, desc_bytes, EVENT_COUNT as u16).unwrap();
        // Simulate the device: three completed entries, then used.idx = 3.
        let events = [
            InputEvent {
                ev_type: EV_KEY,
                code: 30,
                value: 1,
            },
            InputEvent {
                ev_type: EV_KEY,
                code: 30,
                value: 0,
            },
            InputEvent {
                ev_type: EV_KEY,
                code: 48,
                value: 1,
            },
        ];
        for (i, event) in events.iter().enumerate() {
            let slot = i;
            let mut w = device.writer();
            w.skip(4 + 8 * slot);
            w.write_val::<u32>(&(slot as u32)).unwrap();
            w.write_val::<u32>(&(EVENT_SIZE as u32)).unwrap();
            let mut w = buffers.writer();
            w.skip(slot * EVENT_SIZE);
            w.write_val::<u16>(&event.ev_type).unwrap();
            w.write_val::<u16>(&event.code).unwrap();
            w.write_val::<u32>(&event.value).unwrap();
        }
        let mut w = device.writer();
        w.skip(2);
        w.write_val::<u16>(&(events.len() as u16)).unwrap();

        // Consume one per call, in order.
        let mut avail_idx: u16 = EVENT_COUNT as u16;
        let mut last_used_idx: u16 = 0;
        for event in events {
            let (got, next_avail, next_used) = VirtioInput::consume_one(
                &driver,
                &device,
                &buffers,
                desc_bytes,
                queue_size,
                last_used_idx,
                avail_idx,
            )
            .unwrap();
            assert_eq!(got, event, "event out of order");
            avail_idx = next_avail;
            last_used_idx = next_used;
        }
        // Nothing left: a zero span means no event (the same rule poll uses).
        assert!(check_used_index_span(last_used_idx, last_used_idx, queue_size).is_ok());
        // The re-queues advanced the available bookkeeping by three.
        assert_eq!(avail_idx, EVENT_COUNT as u16 + 3);
    }

    // The queue layout is pure bookkeeping on DMA memory and is tested
    // directly: descriptor i at 16*i, avail entry i at desc_bytes + 4 + 2*i,
    // the avail index at desc_bytes + 2.
    fn layout_desc_bytes() -> usize {
        DESC_SIZE * EVENT_COUNT
    }

    fn read_u16(dma: &DmaCoherent, offset: usize) -> u16 {
        let mut r = dma.reader();
        r.skip(offset);
        r.read_once()
            .unwrap_or_else(|e| panic!("u16 read at {} failed: {:?}", offset, e))
    }

    #[ktest]
    fn input_layout_descriptors_are_at_16_byte_slots() {
        let driver = DmaCoherent::alloc(1, true).unwrap();
        let buffers_base: u64 = 0x0000_1000;
        publish_receive_buffers(&driver, layout_desc_bytes(), buffers_base).unwrap();
        for i in 0..EVENT_COUNT {
            let mut r = driver.reader();
            r.skip(i * DESC_SIZE);
            let addr: u64 = r.read_once().unwrap();
            let len: u32 = r.read_once().unwrap();
            let flags: u16 = r.read_once().unwrap();
            let next: u16 = r.read_once().unwrap();
            assert_eq!(addr, buffers_base + (i * EVENT_SIZE) as u64, "desc {}", i);
            assert_eq!(len, EVENT_SIZE as u32, "desc {}", i);
            assert_eq!(flags, DESC_FLAG_WRITE, "desc {}", i);
            assert_eq!(next, 0, "desc {}", i);
        }
    }

    #[ktest]
    fn input_layout_avail_entries_and_index() {
        let driver = DmaCoherent::alloc(1, true).unwrap();
        let desc_bytes = layout_desc_bytes();
        publish_receive_buffers(&driver, desc_bytes, 0x0000_1000).unwrap();
        for i in 0..EVENT_COUNT {
            assert_eq!(
                read_u16(&driver, desc_bytes + 4 + 2 * i),
                i as u16,
                "avail entry {}",
                i
            );
        }
        assert_eq!(
            read_u16(&driver, desc_bytes + 2),
            EVENT_COUNT as u16,
            "avail index"
        );
    }

    #[ktest]
    fn input_layout_requeue_updates_entry_and_index() {
        let driver = DmaCoherent::alloc(1, true).unwrap();
        let desc_bytes = layout_desc_bytes();
        publish_receive_buffers(&driver, desc_bytes, 0x0000_1000).unwrap();
        // Slot and head deliberately differ, so a conflation of the two
        // cannot pass.
        requeue_buffer(&driver, desc_bytes, 3, 5, 9).unwrap();
        assert_eq!(read_u16(&driver, desc_bytes + 4 + 2 * 3), 5, "entry");
        assert_eq!(read_u16(&driver, desc_bytes + 2), 9, "index");
    }
}
