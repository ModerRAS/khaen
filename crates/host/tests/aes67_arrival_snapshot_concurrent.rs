//! 自适应快照的并发/零分配门禁（T312）。
//!
//! 本文件只放一个测试：全局分配计数只统计**当前测试线程**的分配（thread_local Cell），
//! 因此读侧线程的计量窗口不会被写侧线程的分配污染；但同一二进制里不要放别的测试，
//! 保证计数干净。

// clippy 对已经是 const 块的 thread_local 初始化有误报，显式放行。
#![allow(clippy::missing_const_for_thread_local)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use khaen_host::aes67_input::{Aes67Input, Aes67InputConfig};

/// 统计分配次数的全局分配器：只累加当前线程的分配计数（thread_local Cell，无锁无分配）。
struct CountingAllocator;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const PT: u8 = 98;
const SSRC: u32 = 0x0bad_cafe;
const BLOCK: usize = 128;
const BLOCK_NS: u64 = 2_666_666;

fn allocation_count() -> usize {
    ALLOCATIONS.with(Cell::get)
}

fn reset_allocation_count() {
    ALLOCATIONS.with(|count| count.set(0));
}

fn config() -> Aes67InputConfig {
    Aes67InputConfig {
        channels: 2,
        channels_map: vec![0, 1],
        output_channels: 2,
        block_frames: BLOCK,
        sample_rate: 48_000,
        payload_type: PT,
        jitter_target_frames: 192,
        expected_ssrc: None,
        adaptive: true,
        ..Aes67InputConfig::default()
    }
}

/// 一个可复用的 RTP/L24 包（12 字节头 + 全声道非零 payload）；时序字段在发送前改写。
fn packet_template() -> Vec<u8> {
    let samples = BLOCK * 2;
    let mut out = vec![0u8; 12 + samples * 3];
    out[0] = 0x80;
    out[1] = PT;
    out[8..12].copy_from_slice(&SSRC.to_be_bytes());
    for index in 0..samples {
        let raw = (index as u32).wrapping_mul(7).wrapping_add(1) & 0x00ff_ffff;
        let bytes = raw.to_be_bytes();
        let offset = 12 + index * 3;
        out[offset..offset + 3].copy_from_slice(&bytes[1..4]);
    }
    out
}

fn write_timing(packet: &mut [u8], index: u64) {
    let sequence = (index & 0xffff) as u16;
    let timestamp = 1000u32.wrapping_add((index as u32).wrapping_mul(BLOCK as u32));
    packet[2..4].copy_from_slice(&sequence.to_be_bytes());
    packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
}

#[test]
fn snapshot_is_lock_free_and_allocation_free_while_the_block_thread_writes() {
    let input = Aes67Input::new_with_asrc(config(), None).expect("input");
    // 读侧线程拿到的是同一份快照单元（构造后 clone 一次；之后不再分配）。
    let cell = Arc::clone(input.adaptive_snapshot_cell());
    let stop = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));

    let writer_stop = Arc::clone(&stop);
    let writer_started = Arc::clone(&started);
    let writer = thread::spawn(move || {
        let mut input = input;
        let mut packet = packet_template();
        let mut block = vec![0.0f32; BLOCK * 2];
        let mut index = 0u64;
        while !writer_stop.load(Ordering::Relaxed) {
            write_timing(&mut packet, index);
            // 每 16 包一次 4 ms 迟到尖峰（T340）：探针必须有缺口证据，控制器才会真的产生
            // 调整；否则这个并发测试里的写侧是空转（snapshot.adjustments 恒 0）。
            let spike_ns = if index % 16 == 8 { 4_000_000 } else { 0 };
            let arrival_ns = 1_000_000 + index.wrapping_mul(BLOCK_NS) + spike_ns;
            let _ = input.feed_packet_at(&packet, arrival_ns);
            let _ = input.fill_block(&mut block);
            // 每 16 包轮询一次：now_ns 用与到达时刻同一个单调钟的模拟值。
            if index.is_multiple_of(16) {
                let now_ns = 1_000_000_000 + index.wrapping_mul(BLOCK_NS);
                let _ = input.poll_adaptive_at(BLOCK as u64, BLOCK_NS, now_ns);
            }
            index = index.wrapping_add(1);
            if index == 64 {
                writer_started.store(true, Ordering::Release);
            }
        }
        input
    });

    let reader_stop = Arc::clone(&stop);
    let reader_started = Arc::clone(&started);
    let reader_cell = Arc::clone(&cell);
    let reader = thread::spawn(move || {
        // 预热：线程局部存储/分配器的懒惰初始化放到计量窗口之外。
        let _ = reader_cell.snapshot();
        let _ = allocation_count();
        while !reader_started.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        reset_allocation_count();
        let mut iterations = 0u64;
        while !reader_stop.load(Ordering::Relaxed) && iterations < 200_000 {
            let snapshot = reader_cell.snapshot();
            if let Some(probe) = snapshot.probe {
                assert!(probe.samples > 0, "探针有样本就必须给出 >0 的计数");
                assert!(
                    probe.min_ms <= probe.max_ms,
                    "min_ms 不得大于 max_ms：min={} max={}",
                    probe.min_ms,
                    probe.max_ms
                );
            }
            assert!(snapshot.recent_adjustments.len() <= 16);
            assert!(snapshot.adjustments >= snapshot.recent_adjustments.len() as u64);
            for record in snapshot.recent_adjustments.as_slice() {
                assert_ne!(
                    record.before_frames, record.after_frames,
                    "每条记录都必须是一次真实变化"
                );
            }
            iterations += 1;
        }
        let allocations = allocation_count();
        (iterations, allocations)
    });

    let (iterations, allocations) = reader.join().expect("reader thread");
    stop.store(true, Ordering::Release);
    let input = writer.join().expect("writer thread");

    assert!(iterations > 1_000, "读侧至少跑了 {iterations} 次");
    assert_eq!(
        allocations, 0,
        "snapshot() 是纯读：并发写期间不得分配（实际 {allocations} 次）"
    );
    // 写侧确实产生过调整（不是空转）：否则并发测试没有意义。
    let snapshot = input.adaptive_snapshot();
    assert!(
        snapshot.adjustments > 0,
        "RT 写侧必须真的产生过调整，实际 {} 次",
        snapshot.adjustments
    );
    assert_eq!(cell.snapshot(), snapshot);
}
