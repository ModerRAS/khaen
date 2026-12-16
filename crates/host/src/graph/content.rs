//! content 段：容器通道到 lane 的静态映射与折叠增益。
//!
//! 运行期不做动态混音：每 lane 的输入通道列表与线性增益在编译期固定。单源、增益 1.0 的
//! 映射在编译期折叠为逐样本拷贝（identity 判据），保证与输入逐位相等；没有任何折叠项的
//! lane 输出 +0.0（静音）。
//!
//! # T404b：content 长 FIR 复用 crossover 内核
//!
//! 每 lane 恰好一条 FIR fold、增益 1.0、tap ≤ `DIRECT_MAX_TAPS` 时，不再逐样本跑标量环形
//! 直算，而是复用 [`CrossoverStage`](super::crossover::CrossoverStage) 的 direct / UPOLS 分区
//! 内核（同一份 `KernelPath` 派发：`Scalar` 标量参考 / `Optimized` SIMD）。T403 的 6 条
//! HF 支路 FIR（1536/4096 taps）因此从占整图 80–92% 降到个位数百分比；纯单线程、无 worker、
//! 无 syscall。其余情况（IIR、同 lane 多条折叠加权、gain != 1、超长/非法 tap）仍走本模块的
//! 标量 fold runtime，行为与改动前一致；非法 FIR 系数仍由 content 校验拒绝。
//!
//! 数值口径：`Scalar` direct 与改动前逐位一致；`Optimized` direct 与标量参考在 f32 舍入内
//! （实测 rel L2 ≈ 5e-8，taps ≤ 96）；UPOLS 分区（taps > 96）与标量参考 rel L2 ≤ 1e-6、
//! 单样本 abs ≤ 1e-6（实测 4096 taps：rel L2 9.6e-7、max abs 6.3e-7）。`fold_filter_audio` /
//! `content.rs` 单测钉住 copy lane 逐位与 FIR 参考容差。
//!
//! 边界：与 crossover 分区 lane 相同，`PlanGraph::process` 的 partial 末块（frames < B）对
//! 走 UPOLS 的 content fast FIR lane 是**终止性 DRAIN**（下一次调用从新 epoch 开始）；生产
//! 路径始终整块（frames == chunk_frames）。IIR / 回退标量 FIR lane 仍是可拼接的跨块状态。
//! 每个 worker/主线程各持一份独立 stage 与状态；lane 区间拆分时只推进本区间的 fast FIR lane。

use khaen_core::kernels::direct::DIRECT_MAX_TAPS;
use khaen_core::plan::{
    ContentSection, CrossoverFilter, CrossoverSection, FoldFilter, FoldFilterMode, PeqSection,
};

use super::crossover::CrossoverStage;
use super::{CompileError, KernelPath};

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;

/// 空闲退避前的短暂自旋轮数（本机约 0.4 ms）。足够覆盖主线程发布/唤醒的抖动，但远短于
/// 48 kHz / 128 帧（2.67 ms）与 / 256 帧（5.33 ms）的块间隔：连续流中 worker 每块完成后
/// 也会 park，把 CPU 让给同核的 PTP；下一块由主线程 unpark。
const IDLE_SPIN_ITERS: usize = 30_000;

/// 单 lane 的映射方式（编译期固定）。
#[derive(Debug)]
enum LaneMap {
    /// 逐样本拷贝源通道（单源、增益 1.0）。
    Copy(usize),
    /// 源通道按增益求和（可选逐条滤波），列表顺序即累加顺序。
    Fold(Vec<FoldTap>),
    /// 没有折叠项：静音。
    Silent,
}

/// 单条 fold 的运行时形态：源平面、增益、可选滤波器。
#[derive(Debug)]
struct FoldTap {
    src: usize,
    gain: f32,
    /// `None` = 纯增益（快路径）；`Some` = 逐样本滤波。
    filter: Option<Box<FoldRuntime>>,
}

/// fold 滤波器的运行期状态（构造期分配，运行期只改状态值）。
#[derive(Debug)]
struct FoldRuntime {
    /// IIR：biquad 级联（空 = 走 FIR）。
    sections: Vec<PeqSection>,
    /// 每段 2 个状态（f64：级联里 f32 舍入会累积成可测失真）。
    state: Vec<f64>,
    /// FIR：抽头（空 = 走 IIR）。
    taps: Vec<f32>,
    /// FIR 环形历史（长度 = taps，`cursor` 指向最新样本）。
    hist: Vec<f32>,
    cursor: usize,
}

impl FoldRuntime {
    /// 逐样本运行；IIR 用 DF-II transposed，FIR 用环形历史直算。
    fn run(&mut self, input: f32) -> f32 {
        if !self.sections.is_empty() {
            let mut value = f64::from(input);
            let mut index = 0;
            while index < self.sections.len() {
                let section = self.sections[index];
                let (b0, b1, b2) = (
                    f64::from(section.b0),
                    f64::from(section.b1),
                    f64::from(section.b2),
                );
                let (a1, a2) = (f64::from(section.a1), f64::from(section.a2));
                let mut z1 = self.state[index * 2];
                let mut z2 = self.state[index * 2 + 1];
                let y = b0 * value + z1;
                z1 = b1 * value - a1 * y + z2;
                z2 = b2 * value - a2 * y;
                self.state[index * 2] = z1;
                self.state[index * 2 + 1] = z2;
                value = y;
                index += 1;
            }
            return value as f32;
        }
        let taps = self.taps.len();
        self.hist[self.cursor] = input;
        let mut acc = 0.0f32;
        let mut index = self.cursor;
        let mut k = 0;
        while k < taps {
            acc += self.taps[k] * self.hist[index];
            index = if index == 0 { taps - 1 } else { index - 1 };
            k += 1;
        }
        self.cursor = (self.cursor + 1) % taps;
        acc
    }
}

/// content 段状态：每 lane 的映射表。
#[derive(Debug)]
pub(crate) struct ContentStage {
    /// 每 lane 的映射方式。
    lanes: Vec<LaneMap>,
    /// 复用 crossover 内核的 HF 分支 FIR lane（单条 FIR fold、增益 1.0）。
    fast_fir: Option<FastFirStage>,
}

#[derive(Debug)]
struct FastFirLane {
    dst: usize,
    src: usize,
}

/// 复用 crossover 段的 direct/UPOLS 内核跑 content 的 FIR fold；每 lane 独立状态。
#[derive(Debug)]
struct FastFirStage {
    stage: CrossoverStage,
    input: Vec<f32>,
    output: Vec<f32>,
    lanes: Vec<FastFirLane>,
}

impl ContentStage {
    /// 编译 content 段；缺少区段时按 `lane == channel` 恒等映射处理。
    pub(crate) fn compile(
        section: Option<&ContentSection>,
        in_channels: usize,
        lanes: usize,
        chunk_frames: usize,
        path: KernelPath,
    ) -> Result<Self, CompileError> {
        if lanes == 0 || in_channels == 0 {
            return Err(CompileError::InvalidSection(
                "content needs positive in_channels and lanes",
            ));
        }
        // 快速路径只接「每 lane 恰好一条、增益 1.0、FIR、tap 不超内核上限」的 fold；
        // 其余情况（IIR、多条折叠加权、超长 FIR）继续走下面的标量路径。
        let mut fast_candidates: Vec<Option<(usize, Vec<f32>)>> = vec![None; lanes];
        if let Some(section) = section {
            let mut fold_counts = vec![0usize; lanes];
            for fold in &section.folds {
                let dst = fold.dst as usize;
                if dst < lanes {
                    fold_counts[dst] += 1;
                }
            }
            for fold in &section.folds {
                let src = fold.src as usize;
                let dst = fold.dst as usize;
                if src >= in_channels || dst >= lanes || fold_counts[dst] != 1 || fold.gain != 1.0 {
                    continue;
                }
                if let Some(spec) = &fold.filter {
                    if spec.mode == FoldFilterMode::Fir
                        && spec.sections.is_empty()
                        && !spec.taps.is_empty()
                        && spec.taps.len() <= DIRECT_MAX_TAPS
                        && spec.taps.iter().all(|tap| tap.is_finite())
                    {
                        fast_candidates[dst] = Some((src, spec.taps.clone()));
                    }
                }
            }
        }
        let mut folds: Vec<Vec<FoldTap>> = (0..lanes).map(|_| Vec::new()).collect();
        match section {
            Some(section) => {
                for fold in &section.folds {
                    let src = fold.src as usize;
                    let dst = fold.dst as usize;
                    if src >= in_channels {
                        return Err(CompileError::InvalidSection(
                            "content fold source out of range",
                        ));
                    }
                    if dst >= lanes {
                        return Err(CompileError::InvalidSection(
                            "content fold lane out of range",
                        ));
                    }
                    if !fold.gain.is_finite() {
                        return Err(CompileError::NonFiniteCoefficient("content fold gain"));
                    }
                    if fast_candidates[dst].is_some() {
                        // 交给 fast_fir；本 lane 的唯一 fold 不进入标量列表。
                        continue;
                    }
                    let filter = match &fold.filter {
                        None => None,
                        Some(spec) => Some(Box::new(Self::build_filter(spec)?)),
                    };
                    folds[dst].push(FoldTap {
                        src,
                        gain: fold.gain,
                        filter,
                    });
                }
            }
            None => {
                // 缺省 content：通道 i 直接进 lane i（恒等映射）。
                for (lane, list) in folds.iter_mut().enumerate() {
                    if lane < in_channels {
                        list.push(FoldTap {
                            src: lane,
                            gain: 1.0,
                            filter: None,
                        });
                    }
                }
            }
        }
        let fast_fir = if fast_candidates.iter().any(|slot| slot.is_some()) {
            let mut filters = Vec::new();
            let mut fast_lanes = Vec::new();
            for (dst, slot) in fast_candidates.iter().enumerate() {
                if let Some((src, taps)) = slot {
                    filters.push(CrossoverFilter::fir(dst as u16, taps.clone()));
                    fast_lanes.push(FastFirLane { dst, src: *src });
                }
            }
            let synth = CrossoverSection {
                lanes: lanes as u16,
                filters,
            };
            let stage = CrossoverStage::compile(Some(&synth), lanes, chunk_frames, path)?;
            Some(FastFirStage {
                stage,
                input: vec![0.0f32; lanes * chunk_frames],
                output: vec![0.0f32; lanes * chunk_frames],
                lanes: fast_lanes,
            })
        } else {
            None
        };
        let lanes = folds
            .into_iter()
            .map(|list| {
                if list.is_empty() {
                    LaneMap::Silent
                } else if list.len() == 1 && list[0].gain == 1.0 && list[0].filter.is_none() {
                    LaneMap::Copy(list[0].src)
                } else {
                    LaneMap::Fold(list)
                }
            })
            .collect();
        Ok(Self { lanes, fast_fir })
    }

    /// [NONRT] 构造 fold 滤波器（状态一次分配完，RT 只改数值）。
    fn build_filter(spec: &FoldFilter) -> Result<FoldRuntime, CompileError> {
        // 上限与 core 的编码上限一致（1 << 16），挡住恶意 plan 在 RT 线程上炸内存。
        const MAX_SIZE: usize = 1 << 16;
        match spec.mode {
            FoldFilterMode::Iir => {
                if spec.sections.is_empty() {
                    return Err(CompileError::InvalidSection(
                        "content fold filter has no iir sections",
                    ));
                }
                if !spec.taps.is_empty() {
                    return Err(CompileError::InvalidSection(
                        "content fold filter iir record carries fir taps",
                    ));
                }
                if spec.sections.len() > MAX_SIZE {
                    return Err(CompileError::InvalidSection(
                        "content fold filter too large",
                    ));
                }
                for section in &spec.sections {
                    for coeff in [section.b0, section.b1, section.b2, section.a1, section.a2] {
                        if !coeff.is_finite() {
                            return Err(CompileError::NonFiniteCoefficient("content fold filter"));
                        }
                    }
                }
                Ok(FoldRuntime {
                    sections: spec.sections.clone(),
                    state: vec![0.0f64; spec.sections.len() * 2],
                    taps: Vec::new(),
                    hist: Vec::new(),
                    cursor: 0,
                })
            }
            FoldFilterMode::Fir => {
                if spec.taps.is_empty() {
                    return Err(CompileError::InvalidSection(
                        "content fold filter has no fir taps",
                    ));
                }
                if !spec.sections.is_empty() {
                    return Err(CompileError::InvalidSection(
                        "content fold filter fir record carries iir sections",
                    ));
                }
                if spec.taps.len() > MAX_SIZE {
                    return Err(CompileError::InvalidSection(
                        "content fold filter too large",
                    ));
                }
                for tap in &spec.taps {
                    if !tap.is_finite() {
                        return Err(CompileError::NonFiniteCoefficient("content fold fır tap"));
                    }
                }
                Ok(FoldRuntime {
                    sections: Vec::new(),
                    state: Vec::new(),
                    taps: spec.taps.clone(),
                    hist: vec![0.0f32; spec.taps.len()],
                    cursor: 0,
                })
            }
        }
    }

    /// 处理一个子块：`input` 为 `in_channels` 个平面，`output` 为 `lanes` 个平面。
    pub(crate) fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        stride: usize,
        frames: usize,
    ) {
        let lanes = self.lanes.len();
        self.process_lane_range(0..lanes, input, output, stride, frames);
    }

    /// 只处理一段连续 lane（离线并行原型/bench 用；生产 `process` 仍是 0..全部 lane）。
    ///
    /// 各 lane 的映射与 FIR 状态互相独立，因此调用方可以把 lane 区间拆给不同线程；
    /// 输出必须仍按原 lane 偏移写入（`output[lane * stride..]`）。
    pub(crate) fn process_lane_range(
        &mut self,
        lane_range: std::ops::Range<usize>,
        input: &[f32],
        output: &mut [f32],
        stride: usize,
        frames: usize,
    ) {
        let Self {
            lanes: scalar_lanes,
            fast_fir,
        } = self;
        for (offset, map) in scalar_lanes[lane_range.clone()].iter_mut().enumerate() {
            let lane = lane_range.start + offset;
            let out = &mut output[lane * stride..lane * stride + frames];
            match map {
                LaneMap::Copy(src) => {
                    let src = *src;
                    let inp = &input[src * stride..src * stride + frames];
                    out.copy_from_slice(inp);
                }
                LaneMap::Silent => out.fill(0.0),
                LaneMap::Fold(folds) => {
                    // 快路径：没有任何滤波器时保持改动前的逐样本累加（不引入分支与转换）。
                    if folds.iter().all(|fold| fold.filter.is_none()) {
                        out.fill(0.0);
                        for fold in folds.iter() {
                            let inp = &input[fold.src * stride..fold.src * stride + frames];
                            let gain = fold.gain;
                            for (target, sample) in out.iter_mut().zip(inp.iter()) {
                                *target += gain * *sample;
                            }
                        }
                        continue;
                    }
                    // 慢路径：至少一条 fold 带滤波器，逐样本按列表顺序累加。
                    for (index, target) in out.iter_mut().enumerate() {
                        let mut acc = 0.0f32;
                        for fold in folds.iter_mut() {
                            let sample = input[fold.src * stride + index];
                            let value = match &mut fold.filter {
                                None => sample,
                                Some(filter) => filter.run(sample),
                            };
                            acc += fold.gain * value;
                        }
                        *target = acc;
                    }
                }
            }
        }
        if let Some(fast) = fast_fir.as_mut() {
            let FastFirStage {
                stage,
                input: fast_in,
                output: fast_out,
                lanes: fast_lanes,
            } = fast;
            let mut any = false;
            for lane in fast_lanes.iter() {
                if lane_range.contains(&lane.dst) {
                    any = true;
                    let src = lane.src * stride;
                    let dst = lane.dst * stride;
                    fast_in[dst..dst + frames].copy_from_slice(&input[src..src + frames]);
                }
            }
            if any {
                // 只推进本区间内的 lane；另一线程持自己的一份 stage/state。
                stage.process_lane_range(lane_range.clone(), fast_in, fast_out, stride, frames);
                for lane in fast_lanes.iter() {
                    if lane_range.contains(&lane.dst) {
                        let dst = lane.dst * stride;
                        output[dst..dst + frames].copy_from_slice(&fast_out[dst..dst + frames]);
                    }
                }
            }
        }
    }
}

/// Shared block handshake for one optional content worker thread.
///
/// The worker only ever touches its own lane range of its own output buffer; the main
/// thread copies those lanes after `done == seq`. Input is read-only from both threads.
struct WorkerShared {
    go: AtomicU64,
    done: AtomicU64,
    stop: AtomicU32,
    /// Spawn handshake: worker stores 1 after pinning (or skipping pin) and before the loop.
    ready: AtomicU32,
    /// 0 = not requested, 1 = pinned, -1 = pin failed. Parent fails closed on -1.
    pin_status: AtomicI32,
    /// Worker publishes 1 before entering `park` and clears it when it starts a block.
    parked: AtomicU32,
    input: AtomicUsize,
    out: AtomicUsize,
    stride: AtomicUsize,
    frames: AtomicUsize,
    /// Worker-private planar output buffer (`lanes * chunk_frames` f32).
    worker_out: UnsafeCell<Vec<f32>>,
}

/// Optional one-thread content helper (T404 prototype; created in compile/control path).
///
/// The RT path only stores atomics and spins on `done`; the worker thread is spawned at
/// compile time and joined in `Drop` (control path). No mutex/channel is used. Pin the
/// process/thread from the control plane in production; this prototype does not set affinity.
pub(crate) struct ContentWorker {
    stage: ContentStage,
    shared: Box<WorkerShared>,
    handle: Option<JoinHandle<()>>,
    worker_thread: std::thread::Thread,
    main_range: std::ops::Range<usize>,
    worker_range: std::ops::Range<usize>,
    next_seq: u64,
}

impl std::fmt::Debug for ContentWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentWorker")
            .field("main_range", &self.main_range)
            .field("worker_range", &self.worker_range)
            .finish()
    }
}

impl ContentWorker {
    /// Spawn one worker when the content section has enough FIR work to split. Returns
    /// `Ok(None)` for plans with no FIR folds (or fewer than two lanes): the graph then
    /// stays on the exact single-thread path. Failure to spawn is a compile error.
    pub(crate) fn spawn(
        section: Option<&ContentSection>,
        in_channels: usize,
        lanes: usize,
        chunk_frames: usize,
        worker_cpu: Option<u32>,
        path: KernelPath,
    ) -> Result<Option<Self>, CompileError> {
        if lanes < 2 {
            return Ok(None);
        }
        let mut weights = vec![0usize; lanes];
        if let Some(section) = section {
            for fold in &section.folds {
                let dst = fold.dst as usize;
                if dst < lanes {
                    if let Some(filter) = &fold.filter {
                        weights[dst] += match filter.mode {
                            FoldFilterMode::Fir => filter.taps.len(),
                            FoldFilterMode::Iir => 1,
                        };
                    }
                }
            }
        }
        let total: usize = weights.iter().sum();
        if total == 0 {
            return Ok(None);
        }
        let mut prefix = 0usize;
        let mut best = (1usize, usize::MAX);
        for split in 1..lanes {
            prefix += weights[split - 1];
            let cost = prefix.max(total - prefix);
            if cost < best.1 {
                best = (split, cost);
            }
        }
        let split = best.0;
        let worker_range = split..lanes;
        let worker_stage = ContentStage::compile(section, in_channels, lanes, chunk_frames, path)?;
        let shared = Box::new(WorkerShared {
            go: AtomicU64::new(0),
            done: AtomicU64::new(0),
            stop: AtomicU32::new(0),
            ready: AtomicU32::new(0),
            pin_status: AtomicI32::new(0),
            parked: AtomicU32::new(0),
            input: AtomicUsize::new(0),
            out: AtomicUsize::new(0),
            stride: AtomicUsize::new(0),
            frames: AtomicUsize::new(0),
            worker_out: UnsafeCell::new(vec![0.0f32; lanes * chunk_frames]),
        });
        let addr = (&*shared as *const WorkerShared) as usize;
        let worker_range_for_thread = worker_range.clone();
        let handle = std::thread::Builder::new()
            .name("khaen-content-worker".to_string())
            .spawn(move || {
                let mut work = worker_stage;
                // SAFETY: `shared` is boxed and stays alive until `ContentWorker::drop`
                // joins this thread (stop is published before join).
                let shared = unsafe { &*(addr as *const WorkerShared) };
                if let Some(cpu) = worker_cpu {
                    let status = if khaen_core::realtime::pin_current_thread_to_cpu(cpu).is_ok() {
                        1
                    } else {
                        -1
                    };
                    shared.pin_status.store(status, Ordering::Release);
                }
                shared.ready.store(1, Ordering::Release);
                let mut seq = 1u64;
                // Keep spinning for a normal inter-block gap; after that park until the main
                // thread unparks it for the next block, so an idle/muted stream burns no CPU.
                // After publishing `parked == 1` the worker rechecks `go` before parking; main
                // publishes `go` then reads `parked` and unparks when it sees 1. Both sides use
                // SeqCst store-load pairs (Dekker): at least one side must observe the other's
                // flag, so no wakeup is lost on x86 store buffers or weaker memory models. A
                // redundant unpark token is harmless.
                let mut spin_left = 0usize;
                loop {
                    if shared.stop.load(Ordering::Acquire) != 0 {
                        break;
                    }
                    if shared.go.load(Ordering::Acquire) == seq {
                        shared.parked.store(0, Ordering::Release);
                        let input_ptr = shared.input.load(Ordering::Relaxed) as *const f32;
                        let out_ptr = shared.out.load(Ordering::Relaxed) as *mut f32;
                        let stride = shared.stride.load(Ordering::Relaxed);
                        let frames = shared.frames.load(Ordering::Relaxed);
                        // SAFETY: main publishes buffers/stride/frames before `go` (Release)
                        // and waits for `done` (Acquire) before invalidating them. Both
                        // buffers are sized for chunk_frames >= frames and lane offsets.
                        let input = unsafe {
                            std::slice::from_raw_parts(input_ptr, in_channels * chunk_frames)
                        };
                        let output = unsafe {
                            std::slice::from_raw_parts_mut(out_ptr, lanes * chunk_frames)
                        };
                        work.process_lane_range(
                            worker_range_for_thread.clone(),
                            input,
                            output,
                            stride,
                            frames,
                        );
                        shared.done.store(seq, Ordering::Release);
                        spin_left = IDLE_SPIN_ITERS;
                        seq = seq.wrapping_add(1);
                        if seq == 0 {
                            seq = 1;
                        }
                    } else if spin_left > 0 {
                        spin_left -= 1;
                        std::hint::spin_loop();
                    } else {
                        shared.parked.store(1, Ordering::SeqCst);
                        if shared.stop.load(Ordering::Acquire) != 0 {
                            break;
                        }
                        if shared.go.load(Ordering::SeqCst) == seq {
                            shared.parked.store(0, Ordering::Release);
                            continue;
                        }
                        std::thread::park();
                    }
                }
            })
            .map_err(|error| {
                CompileError::ContentWorkerSpawn(format!("content worker spawn failed: {error}"))
            })?;
        let worker_thread = handle.thread().clone();
        // Control-path handshake: wait until the worker has completed (or skipped) affinity
        // setup. This is not on the RT path. If an explicit pin was requested and failed, join
        // the worker and fail the compile instead of silently running unpinned.
        while shared.ready.load(Ordering::Acquire) == 0 {
            std::hint::spin_loop();
        }
        if let Some(cpu) = worker_cpu {
            if shared.pin_status.load(Ordering::Acquire) != 1 {
                shared.stop.store(1, Ordering::SeqCst);
                worker_thread.unpark();
                let _ = handle.join();
                return Err(CompileError::ContentWorkerSpawn(format!(
                    "content worker could not be pinned to CPU {cpu}; refusing to run unpinned"
                )));
            }
        }
        Ok(Some(Self {
            stage: ContentStage::compile(section, in_channels, lanes, chunk_frames, path)?,
            shared,
            handle: Some(handle),
            worker_thread,
            main_range: 0..split,
            worker_range,
            next_seq: 1,
        }))
    }

    /// Run one content chunk: main range directly, worker range in the worker's buffer,
    /// then copy the worker lanes into the caller's output after `done`.
    pub(crate) fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        stride: usize,
        frames: usize,
    ) {
        let shared = &*self.shared;
        // SAFETY: main does not hold a reference into `worker_out` across the wait; the
        // worker writes it only between `go` and `done` (and only its own lanes).
        let out_ptr = unsafe { (*shared.worker_out.get()).as_mut_ptr() };
        shared
            .input
            .store(input.as_ptr() as usize, Ordering::Relaxed);
        shared.out.store(out_ptr as usize, Ordering::Relaxed);
        shared.stride.store(stride, Ordering::Relaxed);
        shared.frames.store(frames, Ordering::Relaxed);
        let seq = self.next_seq;
        // SeqCst pairs with the worker's parked.store(SeqCst)/go.load(SeqCst) recheck.
        shared.go.store(seq, Ordering::SeqCst);
        if shared.parked.load(Ordering::SeqCst) == 1 {
            self.worker_thread.unpark();
        }
        self.stage
            .process_lane_range(self.main_range.clone(), input, output, stride, frames);
        while shared.done.load(Ordering::Acquire) != seq {
            std::hint::spin_loop();
        }
        // SAFETY: worker has published done (Release) for this seq and is now waiting
        // for the next go; it will not touch worker_out again until the next call.
        let worker_out = unsafe { &*shared.worker_out.get() };
        for lane in self.worker_range.clone() {
            let start = lane * stride;
            output[start..start + frames].copy_from_slice(&worker_out[start..start + frames]);
        }
        let next = seq.wrapping_add(1);
        self.next_seq = if next == 0 { 1 } else { next };
    }

    /// Diagnostic range split chosen at compile time (tests/bench only).
    #[cfg(test)]
    pub(crate) fn split(&self) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        (self.main_range.clone(), self.worker_range.clone())
    }

    /// 测试/bench 诊断：worker 当前是否停在空闲 park 状态。
    #[cfg(test)]
    pub(crate) fn is_parked(&self) -> bool {
        self.shared.parked.load(Ordering::Acquire) == 1
    }
}

impl Drop for ContentWorker {
    fn drop(&mut self) {
        self.shared.stop.store(1, Ordering::SeqCst);
        self.worker_thread.unpark();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{KernelChoice, KernelDispatch};
    use khaen_core::plan::{Fold, FoldFilterKind, Plan};

    fn auto_path() -> KernelPath {
        KernelDispatch::detect(KernelChoice::Auto).path
    }

    fn compile_content(plan: &Plan) -> ContentStage {
        let content = plan.content.as_ref().expect("plan has content");
        let lanes = content.out_lanes as usize;
        let in_channels = content.in_channels as usize;
        let frames = (plan.block_size as usize).min(khaen_core::kernels::direct::DIRECT_MAX_BLOCK);
        ContentStage::compile(
            plan.content.as_ref(),
            in_channels,
            lanes,
            frames,
            auto_path(),
        )
        .expect("compile content")
    }

    fn naive_fir(input: &[f32], taps: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0f32; input.len()];
        for (i, slot) in out.iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for (k, tap) in taps.iter().enumerate().take(i + 1) {
                acc += *tap * input[i - k];
            }
            *slot = acc;
        }
        out
    }

    fn fir_section(taps: Vec<f32>, gain: f32) -> ContentSection {
        ContentSection {
            in_channels: 1,
            out_lanes: 2,
            folds: vec![
                Fold {
                    src: 0,
                    dst: 0,
                    gain: 1.0,
                    filter: None,
                },
                Fold {
                    src: 0,
                    dst: 1,
                    gain,
                    filter: Some(FoldFilter {
                        kind: FoldFilterKind::LowCut,
                        mode: FoldFilterMode::Fir,
                        label: 0,
                        hz: 0.0,
                        sections: Vec::new(),
                        taps,
                    }),
                },
            ],
        }
    }

    /// T404b：content 单条 FIR fold（增益 1.0）走 crossover 的 direct/UPOLS 内核；
    /// 与标量卷积参考在容差内一致、copy lane 逐位不变、流跨块状态连续。
    #[test]
    fn fast_fir_matches_naive_convolution_and_copy_lane() {
        let frames = 128usize;
        let blocks = 12usize;
        let total = frames * blocks;
        let input: Vec<f32> = (0..total)
            .map(|i| ((i as f32) * 0.013).sin() * 0.25 + ((i as f32) * 0.071).cos() * 0.05)
            .collect();
        for taps_len in [1usize, 32, 96, 97, 192, 1536, 4096] {
            let taps: Vec<f32> = if taps_len == 1 {
                vec![1.0]
            } else {
                (0..taps_len)
                    .map(|k| ((k as f32) * 0.031).sin() * 0.02)
                    .collect()
            };
            let reference = naive_fir(&input, &taps);
            let section = fir_section(taps.clone(), 1.0);
            for path in [KernelPath::Optimized, KernelPath::Scalar] {
                let mut stage = ContentStage::compile(Some(&section), 1, 2, frames, path)
                    .unwrap_or_else(|e| panic!("taps={taps_len} path={path:?}: {e}"));
                assert!(
                    stage.fast_fir.is_some(),
                    "single gain-1 FIR fold must take the fast kernel path (taps={taps_len} path={path:?})"
                );
                let mut got = vec![0.0f32; 2 * frames];
                let mut max_abs = 0.0f64;
                let mut diff_sq = 0.0f64;
                let mut ref_sq = 0.0f64;
                for block in 0..blocks {
                    let start = block * frames;
                    let inp = &input[start..start + frames];
                    stage.process(inp, &mut got, frames, frames);
                    assert_eq!(got[..frames], inp[..], "copy lane must stay bit-exact");
                    for i in 0..frames {
                        let diff = f64::from(got[frames + i]) - f64::from(reference[start + i]);
                        max_abs = max_abs.max(diff.abs());
                        diff_sq += diff * diff;
                        ref_sq += f64::from(reference[start + i]).powi(2);
                    }
                }
                let rel_l2 = (diff_sq / ref_sq.max(1e-30)).sqrt();
                println!(
                    "fast fir taps={taps_len} path={path:?}: max_abs={max_abs:.3e} rel_l2={rel_l2:.3e}"
                );
                assert!(
                    rel_l2 < 2e-6 && max_abs < 2e-5,
                    "fast FIR mismatch taps={taps_len} path={path:?}: rel_l2={rel_l2:.3e} max_abs={max_abs:.3e}"
                );
            }
        }
    }

    #[test]
    fn fast_fir_falls_back_for_gain_multi_fold_and_invalid_taps() {
        let frames = 128usize;
        let taps: Vec<f32> = (0..32).map(|k| ((k as f32) * 0.1).sin() * 0.05).collect();
        let input: Vec<f32> = (0..frames)
            .map(|i| ((i as f32) * 0.03).sin() * 0.2)
            .collect();
        let reference = naive_fir(&input, &taps);

        let mut stage = ContentStage::compile(
            Some(&fir_section(taps.clone(), 2.0)),
            1,
            2,
            frames,
            auto_path(),
        )
        .expect("compile");
        assert!(stage.fast_fir.is_none());
        let mut got = vec![0.0f32; 2 * frames];
        stage.process(&input, &mut got, frames, frames);
        for i in 0..frames {
            assert_eq!(got[frames + i], 2.0 * reference[i]);
        }

        let mut section = fir_section(taps.clone(), 1.0);
        section.folds.push(Fold {
            src: 0,
            dst: 1,
            gain: 0.5,
            filter: Some(FoldFilter {
                kind: FoldFilterKind::HighCut,
                mode: FoldFilterMode::Fir,
                label: 0,
                hz: 0.0,
                sections: Vec::new(),
                taps: taps.clone(),
            }),
        });
        let mut stage =
            ContentStage::compile(Some(&section), 1, 2, frames, auto_path()).expect("compile");
        assert!(stage.fast_fir.is_none());
        stage.process(&input, &mut got, frames, frames);
        for i in 0..frames {
            assert_eq!(got[frames + i], reference[i] + 0.5 * reference[i]);
        }

        let mut bad_taps = taps.clone();
        bad_taps[3] = f32::NAN;
        let err =
            ContentStage::compile(Some(&fir_section(bad_taps, 1.0)), 1, 2, frames, auto_path())
                .expect_err("non-finite tap must be rejected");
        assert_eq!(
            err,
            CompileError::NonFiniteCoefficient("content fold fır tap")
        );
    }

    /// T404：content 段 HF FIR 两线程上界（只读真实 plan；不算 dispatch/merge，不代表生产）。
    /// 运行：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_content_two_thread_hf_fir`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_content_two_thread_hf_fir() {
        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let frames = plan.block_size as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let lanes = content.out_lanes as usize;
        let mut stage_single = compile_content(&plan);
        let first_fir = stage_single
            .lanes
            .iter()
            .position(
                |m| matches!(m, LaneMap::Fold(folds) if folds.iter().any(|f| f.filter.is_some())),
            )
            .unwrap_or(lanes);
        let heavy = lanes.saturating_sub(first_fir);
        let split = first_fir + heavy.div_ceil(2);
        let mut stage_a = compile_content(&plan);
        let mut stage_b = compile_content(&plan);
        let mut input = vec![0.0f32; in_channels * frames];
        for (i, v) in input.iter_mut().enumerate() {
            *v = ((i as f32) * 0.013).sin() * 0.1;
        }
        let mut out_single = vec![0.0f32; lanes * frames];
        let mut out_a = vec![0.0f32; lanes * frames];
        let mut out_b = vec![0.0f32; lanes * frames];
        let blocks = 1200usize;
        let warmup = 100usize;
        for _ in 0..warmup {
            stage_single.process(&input, &mut out_single, frames, frames);
            stage_a.process_lane_range(0..split, &input, &mut out_a, frames, frames);
            stage_b.process_lane_range(split..lanes, &input, &mut out_b, frames, frames);
        }
        let mut single_times = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            let start = std::time::Instant::now();
            stage_single.process(&input, &mut out_single, frames, frames);
            single_times.push(start.elapsed().as_secs_f64() * 1e6);
            let _ = std::hint::black_box(out_single[0]);
        }
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            let handle_a = scope.spawn(|| {
                for _ in 0..blocks {
                    stage_a.process_lane_range(0..split, &input, &mut out_a, frames, frames);
                }
                let _ = std::hint::black_box(out_a[0]);
            });
            let handle_b = scope.spawn(|| {
                for _ in 0..blocks {
                    stage_b.process_lane_range(split..lanes, &input, &mut out_b, frames, frames);
                }
                let _ = std::hint::black_box(out_b[0]);
            });
            handle_a.join().expect("worker a");
            handle_b.join().expect("worker b");
        });
        let parallel_total_us = start.elapsed().as_secs_f64() * 1e6;
        single_times.sort_by(f64::total_cmp);
        let single_p50 = single_times[blocks / 2];
        let parallel_p50 = parallel_total_us / blocks as f64;
        let mut bit_equal = true;
        for lane in 0..lanes {
            let base = lane * frames;
            let range = base..base + frames;
            let other = if lane < split { &out_a } else { &out_b };
            if out_single[range.clone()] != other[range] {
                bit_equal = false;
            }
        }
        println!(
            "content two threads {path}: frames={frames} lanes={lanes} hf_lanes={heavy} split={split} single_p50={single_p50:.2}us parallel_p50={parallel_p50:.2}us speedup={:.3}x bit_equal={bit_equal}",
            single_p50 / parallel_p50
        );
        assert!(
            bit_equal,
            "parallel lane ranges must match single-thread output bit-exactly"
        );
    }

    /// T404：content 两线程 + 每块 Barrier 同步的代价（persistent threads，但每块握手；仅离线 bench）。
    /// 运行：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_content_two_thread_sync_overhead`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_content_two_thread_sync_overhead() {
        use std::sync::Barrier;

        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let frames = plan.block_size as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let lanes = content.out_lanes as usize;
        let mut stage_single = compile_content(&plan);
        let first_fir = stage_single
            .lanes
            .iter()
            .position(
                |m| matches!(m, LaneMap::Fold(folds) if folds.iter().any(|f| f.filter.is_some())),
            )
            .unwrap_or(lanes);
        let heavy = lanes.saturating_sub(first_fir);
        let split = first_fir + heavy.div_ceil(2);
        let mut stage_a = compile_content(&plan);
        let mut stage_b = compile_content(&plan);
        let mut input = vec![0.0f32; in_channels * frames];
        for (i, v) in input.iter_mut().enumerate() {
            *v = ((i as f32) * 0.013).sin() * 0.1;
        }
        let mut out_single = vec![0.0f32; lanes * frames];
        let mut out_a = vec![0.0f32; lanes * frames];
        let mut out_b = vec![0.0f32; lanes * frames];
        let blocks = 1200usize;
        let warmup = 100usize;
        let mut single_times = Vec::with_capacity(blocks);
        for i in 0..(warmup + blocks) {
            let start = std::time::Instant::now();
            stage_single.process(&input, &mut out_single, frames, frames);
            if i >= warmup {
                single_times.push(start.elapsed().as_secs_f64() * 1e6);
            }
            let _ = std::hint::black_box(out_single[0]);
        }
        let barrier = Barrier::new(2);
        let mut sync_times = Vec::with_capacity(blocks);
        std::thread::scope(|scope| {
            let handle_b = scope.spawn(|| {
                for _ in 0..(warmup + blocks) {
                    stage_b.process_lane_range(split..lanes, &input, &mut out_b, frames, frames);
                    barrier.wait();
                }
                let _ = std::hint::black_box(out_b[0]);
            });
            for i in 0..(warmup + blocks) {
                let start = std::time::Instant::now();
                stage_a.process_lane_range(0..split, &input, &mut out_a, frames, frames);
                barrier.wait();
                if i >= warmup {
                    sync_times.push(start.elapsed().as_secs_f64() * 1e6);
                }
            }
            handle_b.join().expect("worker b");
        });
        let mut bit_equal = true;
        for lane in 0..lanes {
            let base = lane * frames;
            let range = base..base + frames;
            let other = if lane < split { &out_a } else { &out_b };
            if out_single[range.clone()] != other[range] {
                bit_equal = false;
            }
        }
        single_times.sort_by(f64::total_cmp);
        sync_times.sort_by(f64::total_cmp);
        let single_p50 = single_times[blocks / 2];
        let sync_p50 = sync_times[blocks / 2];
        let sync_p90 = sync_times[blocks * 9 / 10];
        println!(
            "content two threads + per-block barrier {path}: frames={frames} lanes={lanes} hf_lanes={heavy} split={split} single_p50={single_p50:.2}us sync_p50={sync_p50:.2}us sync_p90={sync_p90:.2}us speedup_p50={:.3}x bit_equal={bit_equal}",
            single_p50 / sync_p50
        );
        assert!(
            bit_equal,
            "persistent two-worker output must match single-thread output bit-exactly"
        );
    }

    /// T404：原子自旋握手 + 块边界归并拷贝（无 mutex/condvar）。worker 写 `out_b` 的 lane
    /// 区间，主线程完成后把该区间拷回 `out_a`，再与单线程输出逐位比较；仅离线 bench。
    /// 运行：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --ignored --nocapture bench_content_two_thread_atomic_handshake`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_content_two_thread_atomic_handshake() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let frames = plan.block_size as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let lanes = content.out_lanes as usize;
        let mut stage_single = compile_content(&plan);
        let first_fir = stage_single
            .lanes
            .iter()
            .position(
                |m| matches!(m, LaneMap::Fold(folds) if folds.iter().any(|f| f.filter.is_some())),
            )
            .unwrap_or(lanes);
        let heavy = lanes.saturating_sub(first_fir);
        let split = first_fir + heavy.div_ceil(2);
        let mut stage_a = compile_content(&plan);
        let mut stage_b = compile_content(&plan);
        let mut input = vec![0.0f32; in_channels * frames];
        for (i, v) in input.iter_mut().enumerate() {
            *v = ((i as f32) * 0.013).sin() * 0.1;
        }
        let blocks = 1200usize;
        let warmup = 100usize;
        let total = (warmup + blocks) as u32;
        let mut out_single = vec![0.0f32; lanes * frames];
        let mut out_a = vec![0.0f32; lanes * frames];
        let mut out_b = vec![0.0f32; lanes * frames];
        let mut single_times = Vec::with_capacity(blocks);
        for i in 0..(warmup + blocks) {
            let start = std::time::Instant::now();
            stage_single.process(&input, &mut out_single, frames, frames);
            if i >= warmup {
                single_times.push(start.elapsed().as_secs_f64() * 1e6);
            }
        }
        struct Handshake {
            go: AtomicU32,
            done: AtomicU32,
        }
        let handshake = Handshake {
            go: AtomicU32::new(0),
            done: AtomicU32::new(0),
        };
        let out_b_addr = out_b.as_mut_ptr() as usize;
        let input_addr = input.as_ptr() as usize;
        let mut atomic_times = Vec::with_capacity(blocks);
        std::thread::scope(|scope| {
            let shared = &handshake;
            let worker = scope.spawn(move || {
                // SAFETY: worker 只写 out_b 的 lane `split..lanes`；主线程只写 out_a，并在
                // `done == seq`（Release/Acquire）之后拷读 out_b 同一区间。out_b 在 scope
                // 结束前不会被 drop/重分配，帧数与 stage 编译时一致。
                let out_b_slice = unsafe {
                    std::slice::from_raw_parts_mut(out_b_addr as *mut f32, lanes * frames)
                };
                // SAFETY: input 在 scope 结束前只读且不重分配；worker 只读它。
                let input_slice = unsafe {
                    std::slice::from_raw_parts(input_addr as *const f32, in_channels * frames)
                };
                for seq in 1..=total {
                    while shared.go.load(Ordering::Acquire) < seq {
                        std::hint::spin_loop();
                    }
                    stage_b.process_lane_range(
                        split..lanes,
                        input_slice,
                        out_b_slice,
                        frames,
                        frames,
                    );
                    shared.done.store(seq, Ordering::Release);
                }
            });
            for seq in 1..=total {
                let start = std::time::Instant::now();
                handshake.go.store(seq, Ordering::Release);
                stage_a.process_lane_range(0..split, &input, &mut out_a, frames, frames);
                while handshake.done.load(Ordering::Acquire) < seq {
                    std::hint::spin_loop();
                }
                // 模拟块边界输出归并：只拷 worker 负责的 lane 区间。
                for lane in split..lanes {
                    let base = lane * frames;
                    let range = base..base + frames;
                    out_a[range.clone()].copy_from_slice(&out_b[range]);
                }
                if (seq as usize) >= warmup {
                    atomic_times.push(start.elapsed().as_secs_f64() * 1e6);
                }
            }
            worker.join().expect("worker join");
        });
        let mut bit_equal = true;
        for lane in 0..lanes {
            let base = lane * frames;
            let range = base..base + frames;
            if out_single[range.clone()] != out_a[range] {
                bit_equal = false;
            }
        }
        single_times.sort_by(f64::total_cmp);
        atomic_times.sort_by(f64::total_cmp);
        let single_p50 = single_times[blocks / 2];
        let atomic_p50 = atomic_times[blocks / 2];
        let atomic_p90 = atomic_times[blocks * 9 / 10];
        println!(
            "content two threads atomic+merge {path}: frames={frames} lanes={lanes} hf_lanes={heavy} split={split} single_p50={single_p50:.2}us atomic_p50={atomic_p50:.2}us atomic_p90={atomic_p90:.2}us speedup_p50={:.3}x bit_equal={bit_equal}",
            single_p50 / atomic_p50
        );
        assert!(
            bit_equal,
            "atomic handshake + merge output must match single-thread bit-exactly"
        );
    }
    #[cfg(windows)]
    fn process_cpu_seconds() -> f64 {
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut core::ffi::c_void;
            fn GetProcessTimes(
                process: *mut core::ffi::c_void,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
        }
        let mut creation = FileTime { low: 0, high: 0 };
        let mut exit = FileTime { low: 0, high: 0 };
        let mut kernel = FileTime { low: 0, high: 0 };
        let mut user = FileTime { low: 0, high: 0 };
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0, "GetProcessTimes failed");
        fn ticks(time: FileTime) -> u64 {
            (u64::from(time.high) << 32) | u64::from(time.low)
        }
        (ticks(kernel) + ticks(user)) as f64 * 1e-7
    }

    /// T404：worker 空闲退避（短自旋 → park/unpark）与恢复延迟、连续流逐位一致。
    /// 运行：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --test-threads=1 --ignored --nocapture bench_content_worker_idle_backoff`
    /// （CPU 断言使用进程级计数，必须单测试串行跑，避免同进程其它测试线程干扰。）
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_content_worker_idle_backoff() {
        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let frames = plan.block_size as usize;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let lanes = content.out_lanes as usize;
        let mut stage_single = compile_content(&plan);
        let mut worker = ContentWorker::spawn(
            plan.content.as_ref(),
            in_channels,
            lanes,
            frames,
            None,
            auto_path(),
        )
        .expect("spawn worker")
        .expect("plan must contain FIR folds for ContentWorker");
        let split = worker.split();
        let mut input = vec![0.0f32; in_channels * frames];
        for (i, v) in input.iter_mut().enumerate() {
            *v = ((i as f32) * 0.013).sin() * 0.1;
        }
        let mut out_single = vec![0.0f32; lanes * frames];
        let mut out_worker = vec![0.0f32; lanes * frames];
        let warmup = 100usize;
        let blocks = 800usize;
        for _ in 0..warmup {
            stage_single.process(&input, &mut out_single, frames, frames);
            worker.process(&input, &mut out_worker, frames, frames);
        }
        let mut block_times = Vec::with_capacity(blocks);
        for _ in 0..blocks {
            stage_single.process(&input, &mut out_single, frames, frames);
            let start = std::time::Instant::now();
            worker.process(&input, &mut out_worker, frames, frames);
            block_times.push(start.elapsed().as_secs_f64() * 1e6);
        }
        // 连续流结束后，worker 应在一个短自旋窗口内进入 park；此后静止等待不再烧 CPU。
        let wait_start = std::time::Instant::now();
        while !worker.is_parked() {
            assert!(
                wait_start.elapsed() < std::time::Duration::from_secs(1),
                "worker did not reach parked state after idle spin window"
            );
            std::thread::sleep(std::time::Duration::from_micros(50));
        }
        let idle_spin_ms = wait_start.elapsed().as_secs_f64() * 1e3;
        #[cfg(windows)]
        let cpu_before = process_cpu_seconds();
        let idle_start = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let idle_wall_ms = idle_start.elapsed().as_secs_f64() * 1e3;
        #[cfg(windows)]
        let idle_cpu_ms = (process_cpu_seconds() - cpu_before) * 1e3;
        let still_parked = worker.is_parked();
        // 从 park 状态恢复：主线程发布下一块时 unpark，测量该块端到端时间。
        let mut resume_times = Vec::with_capacity(20);
        for _ in 0..20 {
            let wait_start = std::time::Instant::now();
            while !worker.is_parked() {
                assert!(
                    wait_start.elapsed() < std::time::Duration::from_secs(1),
                    "worker did not re-enter parked state"
                );
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
            stage_single.process(&input, &mut out_single, frames, frames);
            let start = std::time::Instant::now();
            worker.process(&input, &mut out_worker, frames, frames);
            resume_times.push(start.elapsed().as_secs_f64() * 1e6);
        }
        let bit_equal = out_single == out_worker;
        block_times.sort_by(f64::total_cmp);
        resume_times.sort_by(f64::total_cmp);
        let p50 = block_times[blocks / 2];
        let p90 = block_times[blocks * 9 / 10];
        let resume_p50 = resume_times[resume_times.len() / 2];
        let resume_p90 = resume_times[resume_times.len() * 9 / 10];
        println!(
            "content worker idle backoff {path}: frames={frames} lanes={lanes} split={split:?} spin_window_ms={idle_spin_ms:.2} still_parked={still_parked} idle_wall_ms={idle_wall_ms:.1} block_p50={p50:.2}us block_p90={p90:.2}us resume_p50={resume_p50:.2}us resume_p90={resume_p90:.2}us bit_equal={bit_equal}"
        );
        #[cfg(windows)]
        println!(
            "content worker idle CPU: wall_ms={idle_wall_ms:.1} cpu_ms={idle_cpu_ms:.3} cpu_pct={:.2}",
            idle_cpu_ms / idle_wall_ms * 100.0
        );
        #[cfg(not(windows))]
        let _ = idle_wall_ms;
        assert!(still_parked, "worker must stay parked during idle");
        assert!(
            bit_equal,
            "worker output must match single-thread bit-exactly"
        );
        #[cfg(windows)]
        assert!(
            idle_cpu_ms / idle_wall_ms < 0.10,
            "idle worker must not burn a CPU core"
        );
    }

    /// T404：模拟实时块间隔（128 帧约 2.67 ms、256 帧约 5.33 ms）下，每块间隙 worker 应 park，
    /// 主线程唤醒后恢复并保持逐位一致；同时看进程 CPU 不再被 worker 占满。
    /// 运行：`KHAEN_T404_PLAN=<plan> cargo test -p khaen-host --release --offline --lib -- --test-threads=1 --ignored --nocapture bench_content_worker_park_resume_paced`
    #[test]
    #[ignore = "性能证据：设置 KHAEN_T404_PLAN 并 --release --nocapture"]
    fn bench_content_worker_park_resume_paced() {
        let path = std::env::var("KHAEN_T404_PLAN")
            .expect("set KHAEN_T404_PLAN to a real plan file (e.g. demo-412-b128/dualrate.plan)");
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        let plan = Plan::decode(&bytes).expect("decode plan");
        let frames = plan.block_size as usize;
        let sample_rate = plan.sample_rate as u64;
        let content = plan.content.as_ref().expect("plan has content");
        let in_channels = content.in_channels as usize;
        let lanes = content.out_lanes as usize;
        let mut stage_ref = compile_content(&plan);
        let mut input = vec![0.0f32; in_channels * frames];
        for (i, v) in input.iter_mut().enumerate() {
            *v = ((i as f32) * 0.013).sin() * 0.1;
        }
        let paced = 200usize;
        // 单线程参考在计时窗口外先跑满同样总块数（50 预热 + 200 流），与 paced worker 结束时对齐。
        let mut out_single = vec![0.0f32; lanes * frames];
        for _ in 0..(50 + paced) {
            stage_ref.process(&input, &mut out_single, frames, frames);
        }
        let mut worker = ContentWorker::spawn(
            plan.content.as_ref(),
            in_channels,
            lanes,
            frames,
            None,
            auto_path(),
        )
        .expect("spawn worker")
        .expect("plan must contain FIR folds for ContentWorker");
        let split = worker.split();
        let mut out_worker = vec![0.0f32; lanes * frames];
        for _ in 0..50 {
            worker.process(&input, &mut out_worker, frames, frames);
        }
        let period = std::time::Duration::from_nanos(frames as u64 * 1_000_000_000 / sample_rate);
        let mut resume_times = Vec::with_capacity(paced);
        let mut parked_before = 0usize;
        #[cfg(windows)]
        let cpu_before = process_cpu_seconds();
        let wall_start = std::time::Instant::now();
        for _ in 0..paced {
            let wait_start = std::time::Instant::now();
            while !worker.is_parked() {
                assert!(
                    wait_start.elapsed() < std::time::Duration::from_secs(2),
                    "worker did not park within the simulated block gap"
                );
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
            parked_before += 1;
            let block_start = std::time::Instant::now();
            let start = std::time::Instant::now();
            worker.process(&input, &mut out_worker, frames, frames);
            resume_times.push(start.elapsed().as_secs_f64() * 1e6);
            let elapsed = block_start.elapsed();
            if elapsed < period {
                std::thread::sleep(period - elapsed);
            }
        }
        let wall_ms = wall_start.elapsed().as_secs_f64() * 1e3;
        #[cfg(windows)]
        let cpu_ms = (process_cpu_seconds() - cpu_before) * 1e3;
        let bit_equal = out_single == out_worker;
        resume_times.sort_by(f64::total_cmp);
        let resume_p50 = resume_times[paced / 2];
        let resume_p90 = resume_times[paced * 9 / 10];
        println!(
            "content worker paced {path}: frames={frames} split={split:?} period_ms={:.2} parked_before={parked_before}/{paced} resume_p50={resume_p50:.2}us resume_p90={resume_p90:.2}us bit_equal={bit_equal}",
            period.as_secs_f64() * 1e3
        );
        #[cfg(windows)]
        println!(
            "content worker paced CPU: wall_ms={wall_ms:.1} cpu_ms={cpu_ms:.1} cpu_pct={:.2}",
            cpu_ms / wall_ms * 100.0
        );
        #[cfg(not(windows))]
        let _ = wall_ms;
        assert!(
            parked_before * 10 >= paced * 9,
            "worker should park in at least 90% of real-time block gaps"
        );
        assert!(
            bit_equal,
            "paced worker output must match single-thread bit-exactly"
        );
        // 进程 CPU 含主线程与 worker 的真实 DSP 工作：T403 并行段本身合计约一个核的工作量，
        // 不能拿进程 CPU 百分比当空闲自旋判据（双核实测 92–113%，dualrate 44–73%）。
        // 这里只把 CPU 打印出来作参考；是否让出 CPU 由 parked_before（每块开始前已 park）
        // 证明，流停止后的空闲 CPU 由 bench_content_worker_idle_backoff 单独量（0.000 ms/500 ms）。
    }
}
