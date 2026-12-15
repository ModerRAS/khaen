//! 低频带（`MatrixSection.bands`）实时路径零分配门禁。
//!
//! 本文件只放一个测试：全局分配计数只有在没有并发测试时才是干净的。
//! 计量窗口内不得有任何堆分配——带的低速率平面与累加临时平面都必须在 `PlanGraph::compile` 里分配完。

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use khaen_core::plan::{MatrixBand, MatrixSection, Plan, RoutingSection};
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

const CHANNELS: usize = 2;
const BLOCK_FRAMES: usize = 64;
const SAMPLE_RATE: u32 = 48_000;

fn plan_with_band() -> Plan {
    let mut coeffs = vec![0.0f32; CHANNELS * CHANNELS];
    for lane in 0..CHANNELS {
        coeffs[lane * CHANNELS + lane] = 1.0;
    }
    let mut matrix = MatrixSection::single_band(CHANNELS as u16, CHANNELS as u16, 1, 1, 1, coeffs);
    let mut band_coeffs = vec![0.0f32; CHANNELS * CHANNELS * 2];
    for lane in 0..CHANNELS {
        band_coeffs[(lane * CHANNELS + lane) * 2] = 1.0;
    }
    matrix.bands.push(MatrixBand {
        decimation: 16,
        interpolation: 16,
        taps: 2,
        coeffs: band_coeffs,
    });
    Plan {
        post_fir: None,
        block_size: BLOCK_FRAMES as u32,
        sample_rate: SAMPLE_RATE,
        content: None,
        crossover: None,
        matrix: Some(matrix),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: CHANNELS as u16,
            routes: (0..CHANNELS)
                .map(|lane| (lane as u16, lane as u16))
                .collect(),
        }),
    }
}

#[test]
fn band_processing_does_not_allocate() {
    let config = EngineConfig {
        block_frames: BLOCK_FRAMES,
        sample_rate: SAMPLE_RATE,
        input_channels: CHANNELS,
        output_channels: CHANNELS,
    };
    let plan = plan_with_band();
    let mut graph =
        PlanGraph::compile(&plan, &config, &AdmissionLimits::default()).expect("compile");
    let samples = BLOCK_FRAMES * CHANNELS;
    let input: Vec<f32> = (0..samples)
        .map(|index| ((index as f32) * 0.01).sin())
        .collect();
    let mut output = vec![0.0f32; samples];
    // 预热：第一次 process 允许初始化线程本地/惰性状态。
    graph.process(&input, &mut output);
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    for _ in 0..500 {
        graph.process(&input, &mut output);
    }
    let after = ALLOCATIONS.load(Ordering::Relaxed);
    assert_eq!(after - before, 0, "低频带实时路径不得分配");
}
