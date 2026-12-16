//! content 段：容器通道到 lane 的静态映射与折叠增益。
//!
//! 运行期不做动态混音：每 lane 的输入通道列表与线性增益在编译期固定。单源、增益 1.0 的
//! 映射在编译期折叠为逐样本拷贝（identity 判据），保证与输入逐位相等；没有任何折叠项的
//! lane 输出 +0.0（静音）。

use khaen_core::plan::{ContentSection, FoldFilter, FoldFilterMode, PeqSection};

use super::CompileError;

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
}

impl ContentStage {
    /// 编译 content 段；缺少区段时按 `lane == channel` 恒等映射处理。
    pub(crate) fn compile(
        section: Option<&ContentSection>,
        in_channels: usize,
        lanes: usize,
    ) -> Result<Self, CompileError> {
        if lanes == 0 || in_channels == 0 {
            return Err(CompileError::InvalidSection(
                "content needs positive in_channels and lanes",
            ));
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
        Ok(Self { lanes })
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
        for (offset, map) in self.lanes[lane_range.clone()].iter_mut().enumerate() {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use khaen_core::plan::Plan;

    fn compile_content(plan: &Plan) -> ContentStage {
        let content = plan.content.as_ref().expect("plan has content");
        let lanes = content.out_lanes as usize;
        let in_channels = content.in_channels as usize;
        ContentStage::compile(plan.content.as_ref(), in_channels, lanes).expect("compile content")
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
}
