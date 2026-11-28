#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::{vec, vec::Vec};
use ostd::arch::device::io_port::ReadWriteAccess;
use ostd::io::IoPort;
use ostd::mm::heap::SlotInfo;
use ostd::prelude::*;
use ostd::task::{Task, TaskOptions};
use ostd::timer::{self, Jiffies};

#[ostd::global_frame_allocator]
static FRAME_ALLOCATOR: osdk_frame_allocator::FrameAllocator = osdk_frame_allocator::FrameAllocator;

#[ostd::global_heap_allocator]
static HEAP_ALLOCATOR: osdk_heap_allocator::HeapAllocator = osdk_heap_allocator::HeapAllocator;

#[ostd::global_heap_allocator_slot_map]
const fn slot_map(layout: Layout) -> Option<SlotInfo> {
    osdk_heap_allocator::type_from_layout(layout)
}

static WORKERS_DONE: AtomicUsize = AtomicUsize::new(0);
static TIMER_TICKS: AtomicUsize = AtomicUsize::new(0);

// PCI configuration space is reached through two well-known x86 ports.
const PCI_CONFIG_ADDRESS: u16 = 0xcf8;
const PCI_CONFIG_DATA: u16 = 0xcfc;
const VIRTIO_VENDOR_ID: u16 = 0x1af4;
const VIRTIO_BLOCK_DEVICE_ID: u16 = 0x1042;

// Errors from the bounded PCI scan. Callers report these instead of unwrapping.
#[derive(Debug)]
enum PciError {
    PortUnavailable,
    NoVirtioBlockDevice,
}

fn pci_config_address(bus: u8, device: u8, function: u8, offset: u8) -> u32 {
    0x8000_0000
        | (u32::from(bus) << 16)
        | (u32::from(device) << 11)
        | (u32::from(function) << 8)
        | u32::from(offset & 0xfc)
}

// Scans the fixed PCI topology for a modern virtio block device. The loop is
// bounded by the 256x32x8 address space and returns errors instead of hanging.
fn find_virtio_block() -> Result<(u8, u8, u8, u16), PciError> {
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

// Ten seconds is generous on a healthy QEMU guest.
const MAX_WAIT_JIFFIES: u64 = 10_000;
// Second bound for a timer that stops advancing entirely. On a healthy guest
// the loop exits once ten ticks arrive, within the first few dozen
// milliseconds and after only a few thousand switches, so this bound can
// never fire there; it only fires when nothing else can make progress.
const MAX_WAIT_YIELDS: usize = 1_000_000;

fn worker(name: &'static str, rounds: usize) {
    for i in 0..rounds {
        let scratch = vec![i as u32];
        println!(
            "task {}: round {}, heap in use {} bytes",
            name,
            i,
            osdk_heap_allocator::load_total_slab_size()
        );
        drop(scratch);
        Task::yield_now();
    }
    WORKERS_DONE.fetch_add(1, Ordering::Relaxed);
}

// The kernel entry runs in OSTD's bootstrap context, which is not a
// schedulable task; waiting there would never resume. Everything that
// needs to interleave with other tasks runs here instead.
fn demo_main() {
    // Counts periodic timer interrupts. The callback runs with interrupts
    // off, so it only touches an atomic counter. The kernel currently runs
    // single-CPU, so this per-CPU registration covers the demo's CPU.
    timer::register_callback_on_cpu(|| {
        TIMER_TICKS.fetch_add(1, Ordering::Relaxed);
    });

    let names = ["alpha", "beta", "gamma"];
    for name in names {
        if let Err(e) = TaskOptions::new(move || worker(name, 3)).spawn() {
            panic!("failed to spawn worker {}: {:?}", name, e);
        }
    }
    match find_virtio_block() {
        Ok((bus, device, function, device_id)) => println!(
            "virtio-blk PCI device at {:02x}:{:02x}.{} device id {:04x}",
            bus, device, function, device_id
        ),
        Err(error) => println!(
            "no virtio block PCI device found; booting without a disk: {:?}",
            error
        ),
    }
    println!("spawned 3 worker tasks");

    let mut deadline = Jiffies::elapsed();
    deadline.add(MAX_WAIT_JIFFIES);
    let mut yields = 0;
    while WORKERS_DONE.load(Ordering::Relaxed) < 3 || TIMER_TICKS.load(Ordering::Relaxed) < 10 {
        yields += 1;
        if Jiffies::elapsed().as_u64() >= deadline.as_u64() || yields > MAX_WAIT_YIELDS {
            panic!(
                "demo did not finish: workers done {}, timer ticks {}, yields {}",
                WORKERS_DONE.load(Ordering::Relaxed),
                TIMER_TICKS.load(Ordering::Relaxed),
                yields
            );
        }
        Task::yield_now();
    }
    println!(
        "all 3 workers finished, timer fired {} times; free physical memory: {} bytes",
        TIMER_TICKS.load(Ordering::Relaxed),
        osdk_frame_allocator::load_total_free_size()
    );
    ostd::power::poweroff(ostd::power::ExitCode::Success);
}

#[ostd::main]
fn kernel_main() {
    println!("Hello world from guest kernel!");

    let numbers: Vec<u32> = (0..64).map(|i| i * 3).collect();
    let sum: u32 = numbers.iter().sum();
    println!(
        "heap: allocated {} values, sum {} (expected {})",
        numbers.len(),
        sum,
        6048
    );
    assert_eq!(sum, 6048);

    if let Err(e) = TaskOptions::new(demo_main).spawn() {
        panic!("failed to spawn the demo task: {:?}", e);
    }
}

#[cfg(ktest)]
mod tests {
    use super::*;
    use alloc::sync::Arc;

    #[ktest]
    fn heap_allocates_and_frees() {
        let mut values: Vec<u32> = Vec::new();
        for i in 0..1000 {
            values.push(i);
        }
        assert_eq!(values[999], 999);
        drop(values);
    }

    #[ktest]
    fn pci_finds_virtio_block_device() {
        match find_virtio_block() {
            Ok((_, _, _, device_id)) => assert_eq!(device_id, 0x1042),
            Err(error) => panic!("virtio block PCI device not found: {:?}", error),
        }
    }

    #[ktest]
    fn arc_refcounts_work() {
        let shared = Arc::new([0u8; 128]);
        let cloned = shared.clone();
        assert_eq!(Arc::strong_count(&shared), 2);
        drop(cloned);
        assert_eq!(Arc::strong_count(&shared), 1);
    }
}
