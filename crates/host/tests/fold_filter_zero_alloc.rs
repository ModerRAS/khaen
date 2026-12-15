//! content 段 fold 滤波器的 RT 零分配门禁（独立测试二进制 + 计数全局分配器）。
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use khaen_core::plan::{
    ContentSection, Fold, FoldFilter, FoldFilterKind, FoldFilterMode, MatrixSection, PeqSection,
    Plan, RoutingSection,
};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

struct CountingAllocator;
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn plan() -> Plan {
    let section = PeqSection {
        b0: 0.5,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };
    let filter = FoldFilter {
        kind: FoldFilterKind::HighCut,
        mode: FoldFilterMode::Iir,
        label: 0,
        hz: 200.0,
        sections: vec![section; 2],
        taps: Vec::new(),
    };
    let mut fold = Fold::new(0, 0, 1.0);
    fold.filter = Some(filter);
    Plan {
        post_fir: None,
        block_size: 128,
        sample_rate: 48_000,
        content: Some(ContentSection {
            in_channels: 1,
            out_lanes: 1,
            folds: vec![fold],
        }),
        crossover: None,
        matrix: Some(MatrixSection::single_band(1, 1, 1, 1, 1, vec![1.0])),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: 1,
            routes: vec![(0, 0)],
        }),
    }
}

#[test]
fn filtered_fold_does_not_allocate() {
    let config = EngineConfig {
        block_frames: 128,
        sample_rate: 48_000,
        input_channels: 1,
        output_channels: 1,
    };
    let mut graph =
        PlanGraph::compile(&plan(), &config, &AdmissionLimits::default()).expect("compile");
    let input: Vec<f32> = (0..128).map(|i| ((i as f32) * 0.05).sin() * 0.3).collect();
    let mut output = vec![0.0f32; 128];
    graph.process(&input, &mut output);
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    for _ in 0..500 {
        graph.process(&input, &mut output);
    }
    let after = ALLOCATIONS.load(Ordering::Relaxed);
    assert_eq!(after - before, 0, "带滤波器的 fold 在 RT 路径上不得分配");
}
