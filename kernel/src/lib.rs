#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use core::alloc::Layout;

use alloc::vec::Vec;
use ostd::mm::heap::SlotInfo;
use ostd::prelude::*;

// The buddy frame allocator OSDK ships for client kernels; OSTD calls it
// for every frame allocation.
#[ostd::global_frame_allocator]
static FRAME_ALLOCATOR: osdk_frame_allocator::FrameAllocator =
    osdk_frame_allocator::FrameAllocator;

// The slab heap built on OSTD's Slab and HeapSlot; OSTD calls it for every
// heap allocation.
#[ostd::global_heap_allocator]
static HEAP_ALLOCATOR: osdk_heap_allocator::HeapAllocator =
    osdk_heap_allocator::HeapAllocator;

// Map allocation sizes to the slab slot sizes the heap serves.
#[ostd::global_heap_allocator_slot_map]
const fn slot_map(layout: Layout) -> Option<SlotInfo> {
    osdk_heap_allocator::type_from_layout(layout)
}

#[ostd::main]
fn kernel_main() {
    println!("Hello world from guest kernel!");

    let mut numbers: Vec<u32> = Vec::new();
    for i in 0..64 {
        numbers.push(i * 3);
    }
    let sum: u32 = numbers.iter().sum();
    println!("heap: allocated {} values, sum {} (expected {})", numbers.len(), sum, 6048);
    assert_eq!(sum, 6048);

    println!("heap slab bytes in use: {}", osdk_heap_allocator::load_total_slab_size());
    println!("free physical memory: {} bytes", osdk_frame_allocator::load_total_free_size());
}
