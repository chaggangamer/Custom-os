#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::{vec, vec::Vec};
use ostd::mm::heap::SlotInfo;
use ostd::prelude::*;
use ostd::task::{Task, TaskOptions};
use ostd::timer;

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

// If the timer or the workers cannot finish within this many yields,
// something is broken; report it instead of hanging forever.
const MAX_WAIT_ROUNDS: usize = 1000;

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
    println!("spawned 3 worker tasks");

    let mut rounds = 0;
    while WORKERS_DONE.load(Ordering::Relaxed) < 3 || TIMER_TICKS.load(Ordering::Relaxed) < 10 {
        rounds += 1;
        if rounds > MAX_WAIT_ROUNDS {
            panic!(
                "demo did not finish: workers done {}, timer ticks {}",
                WORKERS_DONE.load(Ordering::Relaxed),
                TIMER_TICKS.load(Ordering::Relaxed)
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
    fn arc_refcounts_work() {
        let shared = Arc::new([0u8; 128]);
        let cloned = shared.clone();
        assert_eq!(Arc::strong_count(&shared), 2);
        drop(cloned);
        assert_eq!(Arc::strong_count(&shared), 1);
    }
}
