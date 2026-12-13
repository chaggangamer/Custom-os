#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

mod virtio_blk;
mod virtio_input;
mod virtio_pci;

use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::{vec, vec::Vec};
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

// Ten seconds is generous on a healthy QEMU guest.
const MAX_WAIT_JIFFIES: u64 = 10_000;
// Second bound for a timer that stops advancing entirely. On a healthy guest
// the loop exits once ten ticks arrive, so this bound only fires when
// nothing else can make progress. It is a practical backstop, not a
// calibrated measurement.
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
    match virtio_blk::with_disk(|disk| Ok::<u64, virtio_blk::BlkError>(disk.capacity())) {
        Ok(Ok(capacity)) => println!("virtio-blk disk ready, {} sectors", capacity),
        Ok(Err(e)) => println!("virtio-blk disk unusable; booting without one: {:?}", e),
        Err(e) => println!("no virtio-blk disk; booting without one: {:?}", e),
    }
    // A keyboard may be waited for, but only for the bounded time inside
    // the driver, and boot continues either way. The marker line is the
    // handshake signal for scripts/test-keyboard.sh, which injects a key
    // through QMP at this point.
    match virtio_input::with_keyboard(|keyboard| {
        println!("virtio-input waiting for a key");
        keyboard.wait_for_key_press()
    }) {
        Ok(Ok(Some(event))) => match virtio_input::key_name(event.code) {
            Some(name) => println!("virtio-input key pressed: {}", name),
            None => println!("virtio-input key pressed: code {}", event.code),
        },
        Ok(Ok(None)) => println!("virtio-input: no key pressed in 1 second"),
        Ok(Err(e)) => println!("virtio-input keyboard unusable; continuing: {:?}", e),
        Err(e) => println!("no virtio-input keyboard; continuing: {:?}", e),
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
    fn virtio_block_device_is_discoverable() {
        // Search through the driver's shared path so this test does not
        // re-acquire the PCI config ports that an open disk already holds
        // (OSTD does not hand them out twice). This keeps the result
        // independent of test order.
        match virtio_blk::with_disk(|disk| Ok::<u64, virtio_blk::BlkError>(disk.capacity())) {
            Ok(Ok(capacity)) => assert!(capacity > 0),
            Ok(Err(e)) => panic!("virtio-blk device found but failed: {:?}", e),
            Err(e) => panic!("virtio block PCI device not found: {:?}", e),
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
