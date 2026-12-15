//! D-1 验收（主机级）：对角 δ 格走快速路径后，PlanGraph 层面的数值行为与实时约束。
//!
//! 覆盖：
//! 1. 部署形态（5 x 5、每格 4081 tap、5 条对角 δ@4080）过准入、编译成功，冲激**恰好**在
//!    第 4080 帧出现，值 = 1.0（逐位，`a = 1` 走免乘变体）；
//! 2. 缩放档（`a = 0.5`）幅度逐位 = 0.5；
//! 3. 实时路径零堆分配（计数全局分配器 + thread-local 武装，500 次 `process`）；
//! 4. 延迟口径（T391）：图自报延迟 = 准入延迟 = 冲激实测峰 = 4080（修前自报 2040，是
//!    `(taps - 1) / 2` 的"容器中心"假设；T390 只改执行方式，T391 才把口径统一成实测的真相）；
//! 5. 非 δ 格仍然按原卷积路径工作（同一张图里混一条 2-tap 密集格）。
//!
//! 运行：`cargo test -p khaen-host --offline --test matrix_delta_cells`。

#![allow(clippy::needless_range_loop, clippy::missing_const_for_thread_local)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use khaen_core::plan::{MatrixSection, Plan, RoutingSection};
use khaen_host::{AdmissionLimits, EngineConfig, PlanGraph, Processor};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK_FRAMES: usize = 128;
/// 部署方案主矩阵的 δ 抽头下标（4080 样本 ≈ 85 ms @ 48 kHz）。
const DELTA_TAP: usize = 4080;

// ===========================================================================
// 计数全局分配器（零分配断言）
// ===========================================================================
//
// 与 `tests/graph_matrix_3k.rs` 同一约定：只有被 `MeasureGuard` 武装的当前测试线程的分配才
// 累加到全局计数；`MEASURE_LOCK` 串行化所有测量窗口，其它测试线程的分配不计入。

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
}

struct CountingAllocator;

fn note_alloc() {
    let _ = TRACKING.try_with(|enabled| {
        if enabled.get() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            note_alloc();
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            note_alloc();
        }
        out
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let out = unsafe { System.alloc_zeroed(layout) };
        if !out.is_null() {
            note_alloc();
        }
        out
    }
}

#[global_allocator]
static GLOBAL_ALLOCATOR: CountingAllocator = CountingAllocator;

static MEASURE_LOCK: Mutex<()> = Mutex::new(());

struct MeasureGuard {
    start: usize,
    thread_id: std::thread::ThreadId,
    _lock: MutexGuard<'static, ()>,
}

impl MeasureGuard {
    fn begin() -> Self {
        let lock = MEASURE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = ALLOC_COUNT.load(Ordering::Relaxed);
        let thread_id = std::thread::current().id();
        TRACKING.with(|enabled| enabled.set(true));
        Self {
            start,
            thread_id,
            _lock: lock,
        }
    }

    fn end(self) -> usize {
        TRACKING.with(|enabled| enabled.set(false));
        assert_eq!(
            self.thread_id,
            std::thread::current().id(),
            "零分配测量窗口跨线程"
        );
        ALLOC_COUNT.load(Ordering::Relaxed) - self.start
    }
}

// ===========================================================================
// 方案 / 信号工具
// ===========================================================================

/// 部署形态的单带满速率矩阵：`lanes x lanes`、每格 `taps` 抽头；`diagonal(i) = (tap, gain)`。
fn diagonal_delta_matrix(lanes: usize, taps: usize, delta: (usize, f32)) -> MatrixSection {
    let mut coeffs = vec![0.0f32; lanes * lanes * taps];
    for lane in 0..lanes {
        coeffs[(lane * lanes + lane) * taps + delta.0] = delta.1;
    }
    MatrixSection::single_band(lanes as u16, lanes as u16, 1, 1, taps as u32, coeffs)
}

/// 只有矩阵段 + 直通路由的方案。
fn matrix_only_plan(matrix: MatrixSection, lanes: usize) -> Plan {
    Plan {
        post_fir: None,
        block_size: BLOCK_FRAMES as u32,
        sample_rate: SAMPLE_RATE,
        content: None,
        crossover: None,
        matrix: Some(matrix),
        protection: None,
        routing: Some(RoutingSection {
            dac_channels: lanes as u16,
            routes: (0..lanes).map(|lane| (lane as u16, lane as u16)).collect(),
        }),
    }
}

fn engine_config(lanes: usize, block_frames: usize) -> EngineConfig {
    EngineConfig {
        block_frames,
        sample_rate: SAMPLE_RATE,
        input_channels: lanes,
        output_channels: lanes,
    }
}

fn compile(plan: &Plan, lanes: usize) -> PlanGraph {
    compile_with(plan, lanes, &AdmissionLimits::default())
}

/// 用给定预算上限编译（低速率大变体要放宽 `max_latency_samples` 才编译得出来）。
fn compile_with(plan: &Plan, lanes: usize, limits: &AdmissionLimits) -> PlanGraph {
    PlanGraph::compile(plan, &engine_config(lanes, BLOCK_FRAMES), limits)
        .unwrap_or_else(|error| panic!("compile plan: {error}"))
}

/// 冲激响应峰所在帧（全速率样本）：绝对值最大的那个样本。
fn impulse_peak_frame(interleaved: &[f32], lanes: usize, lane: usize) -> usize {
    lane_values(interleaved, lanes, lane)
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(frame, _)| frame)
        .expect("输出不能为空")
}

/// 冲激输入：第 0 帧只有 `lane` 有 1.0，其余全 0；按块喂给图，返回整个输出流（帧交错）。
fn run_impulse(mut graph: PlanGraph, lanes: usize, lane: usize, blocks: usize) -> Vec<f32> {
    let mut output = vec![0.0f32; BLOCK_FRAMES * blocks * lanes];
    for block in 0..blocks {
        let mut input = vec![0.0f32; BLOCK_FRAMES * lanes];
        if block == 0 {
            input[lane] = 1.0;
        }
        let start = block * BLOCK_FRAMES * lanes;
        graph.process(&input, &mut output[start..start + BLOCK_FRAMES * lanes]);
    }
    output
}

/// 取某条输出 lane 的整段样本（帧交错 -> 平面）。
fn lane_values(interleaved: &[f32], lanes: usize, lane: usize) -> Vec<f32> {
    interleaved
        .iter()
        .skip(lane)
        .step_by(lanes)
        .copied()
        .collect()
}

/// 每块耗时中位数（先热身 50 块，再跑 `iterations` 次单块计时）。
fn median_block_us(
    graph: &mut PlanGraph,
    input: &[f32],
    output: &mut [f32],
    iterations: usize,
) -> f64 {
    for _ in 0..50 {
        graph.process(input, output);
    }
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = std::time::Instant::now();
        graph.process(input, output);
        samples.push(start.elapsed().as_secs_f64() * 1e6);
    }
    let _ = std::hint::black_box(output[0]);
    samples.sort_by(f64::total_cmp);
    samples[iterations / 2]
}

/// D-1 图级性能证据：部署形态（5 条 δ@4080）整图 `PlanGraph::process` 每块耗时"改动前 vs 改动后"。
///
/// 运行（**必须 --release**，本机数字，只代表这台机器）：
///
/// ~~~text
/// cargo test -p khaen-host --release --offline --test matrix_delta_cells -- --ignored --nocapture bench_deployed_graph
/// ~~~
///
/// "改动前"用同一形状、δ 判定失败的系数集（同一格加一个 1e-3 尾抽头 → 逐样本卷积），所以
/// 两侧的 taps / 非零格数 / 静音格数 / 缓冲长度完全一致。
#[test]
#[ignore = "性能证据：需要 --release 与 --nocapture"]
fn bench_deployed_graph_delta_against_convolution() {
    let lanes = 5;
    let taps = DELTA_TAP + 1;
    let iterations = 1000;
    let budget_us = BLOCK_FRAMES as f64 / 48_000.0 * 1e6;

    let make_coeffs = |conv: bool| {
        let mut coeffs = vec![0.0f32; lanes * lanes * taps];
        for lane in 0..lanes {
            let diag = (lane * lanes + lane) * taps;
            coeffs[diag + DELTA_TAP] = 1.0;
            if conv {
                // 判定失败的一格：加 1e-3 尾抽头（> 1e-12），tap 数不变
                coeffs[diag] = 1e-3;
            }
        }
        coeffs
    };
    let mut delta_graph = compile(
        &matrix_only_plan(
            MatrixSection::single_band(
                lanes as u16,
                lanes as u16,
                1,
                1,
                taps as u32,
                make_coeffs(false),
            ),
            lanes,
        ),
        lanes,
    );
    let mut conv_graph = compile(
        &matrix_only_plan(
            MatrixSection::single_band(
                lanes as u16,
                lanes as u16,
                1,
                1,
                taps as u32,
                make_coeffs(true),
            ),
            lanes,
        ),
        lanes,
    );

    let mut input = vec![0.0f32; BLOCK_FRAMES * lanes];
    let mut output = vec![0.0f32; BLOCK_FRAMES * lanes];
    for frame in 0..BLOCK_FRAMES {
        input[frame * lanes] = if frame % 2 == 0 { 0.5 } else { -0.5 };
    }
    let conv_us = median_block_us(&mut conv_graph, &input, &mut output, iterations);
    let delta_us = median_block_us(&mut delta_graph, &input, &mut output, iterations);
    let ratio = delta_us / conv_us;
    println!("[D-1 图级] 5x5 / taps={taps} / 5 条 δ@{DELTA_TAP} / 块长 {BLOCK_FRAMES} @ 48 kHz");
    println!(
        "  改动前整图：p50 = {conv_us:9.1} µs/块 = {:.1}% 预算",
        conv_us / budget_us * 100.0
    );
    println!(
        "  改动后整图：p50 = {delta_us:9.3} µs/块 = {:.3}% 预算",
        delta_us / budget_us * 100.0
    );
    println!("  比值 = {:.4}%（目标 < 1%）", ratio * 100.0);
    assert!(
        ratio < 0.01,
        "图级 δ 路径 {delta_us} µs 未达到 < 1% 原路径（{conv_us} µs）的目标（比值 {ratio}）"
    );
}

// ===========================================================================
// 测试
// ===========================================================================

/// 部署形态：5 条 δ@4080 的 5x5 矩阵，冲激恰好落在第 4080 帧，且其它 lane 一点不漏。
#[test]
fn deployed_delta_matrix_impulse_lands_at_4080_exactly() {
    let lanes = 5;
    let matrix = diagonal_delta_matrix(lanes, DELTA_TAP + 1, (DELTA_TAP, 1.0));
    let graph = compile(&matrix_only_plan(matrix, lanes), lanes);
    // 延迟口径（T391）：图自报的延迟 = 主抽头位置 = 4080，与下面实测的冲激位置**同一个数**。
    // 修前这里是 2040 —— `(taps - 1) / 2` 的"容器中心"假设，把 4081 tap 容器末尾的 δ@4080
    // 报成了容器中心（审计 §2「延迟三套数」：准入 2040 / 图 12527 / 实测 4080）。
    assert_eq!(graph.estimated_latency_samples(), DELTA_TAP as u64);

    let blocks = 40; // 40 * 128 = 5120 > 4080
    let output = run_impulse(graph, lanes, 0, blocks);
    let lane_0 = lane_values(&output, lanes, 0);
    for (frame, value) in lane_0.iter().enumerate() {
        if frame == DELTA_TAP {
            assert_eq!(
                value.to_bits(),
                1.0f32.to_bits(),
                "冲激应恰好落在第 {DELTA_TAP} 帧且值逐位为 1.0（实得 {value}）"
            );
        } else {
            assert_eq!(*value, 0.0, "第 {frame} 帧不该有能量（实得 {value}）");
        }
    }
    // 其它 lane 全程静音（非对角是整格全 0，silent 跳过）。
    for lane in 1..lanes {
        let values = lane_values(&output, lanes, lane);
        assert!(
            values.iter().all(|value| *value == 0.0),
            "lane {lane} 不该有漏音"
        );
    }
}

/// 缩放档：对角 `a = 0.5` 的 δ 格，冲激幅度逐位 = 0.5。
#[test]
fn scaled_delta_matrix_applies_exact_gain() {
    let lanes = 2;
    let matrix = diagonal_delta_matrix(lanes, DELTA_TAP + 1, (DELTA_TAP, 0.5));
    let graph = compile(&matrix_only_plan(matrix, lanes), lanes);
    let blocks = 34;
    let output = run_impulse(graph, lanes, 1, blocks);
    let lane_1 = lane_values(&output, lanes, 1);
    for (frame, value) in lane_1.iter().enumerate() {
        if frame == DELTA_TAP {
            assert_eq!(
                value.to_bits(),
                0.5f32.to_bits(),
                "缩放档第 {DELTA_TAP} 帧应为逐位 0.5（实得 {value}）"
            );
        } else {
            assert_eq!(*value, 0.0, "第 {frame} 帧不该有能量（实得 {value}）");
        }
    }
}

/// 同一张图里混 δ 格与密集格：两条 lane 各自走对的路径（δ 偏移 / 逐样本卷积）。
#[test]
fn mixed_delta_and_dense_lanes_in_one_graph() {
    let lanes = 2;
    let taps = 8;
    let mut coeffs = vec![0.0f32; lanes * lanes * taps];
    // 行优先：cell(row, col) 的基址 = (row * lanes + col) * taps。
    // (0,0)：δ，3 样本延迟、单位增益（基址 0）。
    coeffs[3] = 1.0;
    // (1,1)：2 抽头密集格，基址 (1 * lanes + 1) * taps（不是 δ：0.25 > 1e-12）。
    let dense_base = (lanes + 1) * taps;
    coeffs[dense_base] = 0.5;
    coeffs[dense_base + 1] = 0.25;
    let matrix = MatrixSection::single_band(lanes as u16, lanes as u16, 1, 1, taps as u32, coeffs);
    let graph = compile(&matrix_only_plan(matrix.clone(), lanes), lanes);
    let blocks = 4;

    // lane 0 的冲激只从 δ 格出来：第 3 帧 = 1.0。
    let lane_0 = lane_values(&run_impulse(graph, lanes, 0, blocks), lanes, 0);
    assert_eq!(lane_0[3].to_bits(), 1.0f32.to_bits());
    assert_eq!(lane_0.iter().sum::<f32>(), 1.0);

    // lane 1 的冲激走密集格：[0.5, 0.25] 的卷积。
    let graph = compile(&matrix_only_plan(matrix.clone(), lanes), lanes);
    let lane_1 = lane_values(&run_impulse(graph, lanes, 1, blocks), lanes, 1);
    assert_eq!(lane_1[0].to_bits(), 0.5f32.to_bits());
    assert_eq!(lane_1[1].to_bits(), 0.25f32.to_bits());
    assert_eq!(lane_1.iter().skip(2).sum::<f32>(), 0.0);
}

/// 实时路径：δ 快路径的 `process` 不做任何堆分配（500 块）。
#[test]
fn delta_matrix_process_is_allocation_free() {
    let lanes = 5;
    let matrix = diagonal_delta_matrix(lanes, DELTA_TAP + 1, (DELTA_TAP, 1.0));
    let mut graph = compile(&matrix_only_plan(matrix, lanes), lanes);
    let mut input = vec![0.0f32; BLOCK_FRAMES * lanes];
    let mut output = vec![0.0f32; BLOCK_FRAMES * lanes];
    // 先跑两块热身（首次访存 / 缺页在构造期之外发生，不该算进 RT 稳态）。
    graph.process(&input, &mut output);
    graph.process(&input, &mut output);
    let guard = MeasureGuard::begin();
    let samples = input.len();
    for block in 0..500 {
        // 让每块的输入都不一样（防止编译器把重复块折叠掉）；只改已有缓冲区，不分配。
        input[block % samples] = if block % 3 == 0 { 0.25 } else { -0.5 };
        graph.process(&input, &mut output);
    }
    let allocations = guard.end();
    assert_eq!(
        allocations, 0,
        "δ 快路径的 RT 路径发生了 {allocations} 次堆分配"
    );
}

// ===========================================================================
// T391：延迟只有一个真相（准入 == 图 == 冲激实测）
// ===========================================================================

/// 部署形态：准入延迟 == 图自报延迟 == 冲激实测峰（全速率样本，允许 ±1）。
///
/// 部署方案（`plan_from_bench` 生成、`plan_probe` 实测过的那个）的主矩阵是
/// 5×5 / 每格 4081 tap / 5 条对角 δ@4080 / `decimation = interpolation = 1`；实测冲激峰在
/// 第 4080 帧 = 85.0 ms @48 kHz。修前同一份方案有三个数：
///
/// ~~~text
/// 准入 `budget.latency_samples`        2040   // (taps - 1) / 2，容器中心假设
/// 图    `estimated_latency_samples()`  12527  // 主轴容器中心 + 低频带容器中心
/// 实测  冲激峰位置                      4080   // plan_probe，单样本冲激
/// ~~~
///
/// 现在两者都调 `graph::matrix::latency_samples`（口径 = 主抽头位置），且等于实测峰。
#[test]
fn deployed_delta_matrix_latency_is_one_number() {
    let lanes = 5;
    let matrix = diagonal_delta_matrix(lanes, DELTA_TAP + 1, (DELTA_TAP, 1.0));
    let plan = matrix_only_plan(matrix, lanes);
    let admission = khaen_host::admission::admit(&plan, &AdmissionLimits::default());
    assert!(
        admission.accepted,
        "部署形态应可准入：{}",
        admission.summary()
    );
    let graph = compile(&plan, lanes);
    let reported = graph.estimated_latency_samples();
    let admitted = admission.budget.latency_samples;

    // 实测：从矩阵输入注入单位冲激（lane 0 的第 0 帧），读输出峰所在帧。
    // 33 块 × 128 帧 = 4224 > 4080，够覆盖峰值。
    let output = run_impulse(graph, lanes, 0, 33);
    let peak = impulse_peak_frame(&output, lanes, 0);

    assert_eq!(peak, DELTA_TAP, "冲激峰应恰好落在第 {DELTA_TAP} 帧");
    assert_eq!(
        admitted, peak as u64,
        "准入延迟 {admitted} 与实测峰 {peak} 不一致：合同值必须是实测的那个"
    );
    assert_eq!(
        reported, peak as u64,
        "图自报延迟 {reported} 与实测峰 {peak} 不一致：图与准入必须同源"
    );
    println!("[T391] 部署形态延迟（全速率样本）：准入 {admitted} / 图 {reported} / 实测峰 {peak}");
}

/// 同一条 4080 延迟线若搬进 16× 抽取域：延迟 = 4080×16 + 重采样器两侧 255 = 65535。
///
/// 这个数是**真的**（实测峰也在第 65535 帧），而且它远超默认预算 8192，所以准入如实拒绝：
/// 1.365 s 的直达声延迟不能进实时链路。测试放宽上限把图编译出来，证明 65535 不是估算偏差。
/// 部署方案的主延迟线必须在全速率域（4080 = 85 ms），这不是巧合而是唯一可行的形态。
#[test]
fn low_rate_delta_latency_is_measured_and_rejected_beyond_budget() {
    let lanes = 5;
    let taps = DELTA_TAP + 1;
    let mut coeffs = vec![0.0f32; lanes * lanes * taps];
    for lane in 0..lanes {
        coeffs[(lane * lanes + lane) * taps + DELTA_TAP] = 1.0;
    }
    let matrix =
        MatrixSection::single_band(lanes as u16, lanes as u16, 16, 16, taps as u32, coeffs);
    let plan = matrix_only_plan(matrix, lanes);

    // 默认预算 8192 样本：65535 必须被 latency 这条理由点名拒绝（不是被别的理由顺手拒掉）。
    let strict = khaen_host::admission::admit(&plan, &AdmissionLimits::default());
    assert!(!strict.accepted, "65535 样本的延迟必须被默认预算拒绝");
    let rejection = strict
        .rejections
        .iter()
        .find(|rejection| rejection.code == "latency")
        .expect("应有 latency 拒绝");
    assert!(
        rejection.detail.contains("65535"),
        "拒绝理由应报真实的 65535 样本：{}",
        rejection.detail
    );

    // 放宽上限：把图编译出来实测峰值，证明准入报的数就是实测的数。
    let limits = AdmissionLimits {
        max_latency_samples: u64::from(u32::MAX),
        ..AdmissionLimits::default()
    };
    let admission = khaen_host::admission::admit(&plan, &limits);
    assert!(admission.accepted, "{}", admission.summary());
    let graph = compile_with(&plan, lanes, &limits);
    let reported = graph.estimated_latency_samples();
    let admitted = admission.budget.latency_samples;
    assert_eq!(admitted, 65535, "4080 × 16 + (16×16 − 1) = 65535");
    assert_eq!(reported, admitted, "图与准入必须同源");

    // 513 块 × 128 帧 = 65664 > 65535。
    let output = run_impulse(graph, lanes, 0, 513);
    let peak = impulse_peak_frame(&output, lanes, 0);
    assert!(
        (peak as i64 - admitted as i64).abs() <= 1,
        "低速率形态实测峰 {peak} 与准入延迟 {admitted} 相差超过 1 样本"
    );
    println!(
        "[T391] 低速率形态延迟（全速率样本）：准入 {admitted} / 图 {reported} / 实测峰 {peak}"
    );
}
