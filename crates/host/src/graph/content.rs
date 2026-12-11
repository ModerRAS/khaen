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
        for (lane, map) in self.lanes.iter_mut().enumerate() {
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
