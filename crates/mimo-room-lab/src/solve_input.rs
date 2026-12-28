//! 算法唯一入口：逐音箱、逐麦位冲激响应，外加系统配置。

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SpeakerSpec {
    pub id: String,
    pub usable_hz: (f64, f64),
    pub is_sub: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PositionRole {
    Fit,
    Check,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PositionSpec {
    pub id: String,
    pub role: PositionRole,
    pub weight: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SystemConfig {
    pub fs_hz: f64,
    pub crossover_hz: f64,
    pub n_inputs: usize,
}

/// 求解输入。这里没有房间真值字段。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SolveInput {
    pub speakers: Vec<SpeakerSpec>,
    pub positions: Vec<PositionSpec>,
    /// `irs[position][speaker][sample]`
    pub irs: Vec<Vec<Vec<f64>>>,
    pub fs_hz: f64,
    pub system: SystemConfig,
}

impl SolveInput {
    pub fn validate(&self) -> Result<()> {
        if self.speakers.is_empty() {
            bail!("至少需要一只音箱");
        }
        if self.positions.is_empty() {
            bail!("至少需要一个测量位置");
        }
        if !(self.fs_hz.is_finite() && self.fs_hz > 0.0) {
            bail!("采样率非法");
        }
        if (self.system.fs_hz - self.fs_hz).abs() > 1e-9 {
            bail!("系统采样率与测量采样率不一致");
        }
        if self.system.n_inputs != self.speakers.len() {
            bail!(
                "当前对照只接受输入数等于音箱数，得到 I={} S={}",
                self.system.n_inputs,
                self.speakers.len()
            );
        }
        if self.irs.len() != self.positions.len() {
            bail!("冲激响应的位置数与位置表不一致");
        }
        let mut fit_weight = 0.0;
        for (p, pos) in self.positions.iter().enumerate() {
            if pos.id.trim().is_empty() {
                bail!("位置名称不能为空");
            }
            if !pos.weight.is_finite() || pos.weight < 0.0 {
                bail!("位置 {} 的权重非法", pos.id);
            }
            if pos.role == PositionRole::Fit {
                fit_weight += pos.weight;
            }
            if self.irs[p].len() != self.speakers.len() {
                bail!("位置 {} 的音箱响应路数不对", pos.id);
            }
            for (s, ir) in self.irs[p].iter().enumerate() {
                if ir.is_empty() {
                    bail!("位置 {} 音箱 {} 缺少冲激响应", pos.id, self.speakers[s].id);
                }
                if ir.iter().any(|v| !v.is_finite()) {
                    bail!(
                        "位置 {} 音箱 {} 的冲激响应含非有限值",
                        pos.id,
                        self.speakers[s].id
                    );
                }
            }
        }
        if fit_weight <= 0.0 {
            bail!("拟合位置权重全为零，拒绝求解");
        }
        Ok(())
    }

    pub fn max_ir_len(&self) -> usize {
        self.irs
            .iter()
            .flat_map(|row| row.iter().map(Vec::len))
            .max()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input() -> SolveInput {
        SolveInput {
            speakers: vec![SpeakerSpec {
                id: "L".into(),
                usable_hz: (20.0, 150.0),
                is_sub: false,
            }],
            positions: vec![PositionSpec {
                id: "seat".into(),
                role: PositionRole::Fit,
                weight: 1.0,
            }],
            irs: vec![vec![vec![0.0, 1.0, 0.0]]],
            fs_hz: 48_000.0,
            system: SystemConfig {
                fs_hz: 48_000.0,
                crossover_hz: 200.0,
                n_inputs: 1,
            },
        }
    }

    #[test]
    fn solve_input_has_no_room_truth_fields() {
        let json = serde_json::to_value(sample_input()).unwrap();
        let text = json.to_string();
        for banned in [
            "absorption",
            "SceneTruth",
            "room_shape",
            "materials",
            "cabinet",
        ] {
            assert!(!text.contains(banned), "求解输入不应包含 {banned}");
        }
        assert!(json.get("irs").is_some());
        assert!(json.get("speakers").is_some());
    }

    #[test]
    fn missing_ir_is_rejected() {
        let mut input = sample_input();
        input.irs[0][0].clear();
        assert!(input.validate().is_err());
    }

    #[test]
    fn missing_absorption_does_not_block_construction() {
        sample_input().validate().unwrap();
    }

    #[test]
    fn all_zero_fit_weights_are_rejected() {
        let mut input = sample_input();
        input.positions[0].weight = 0.0;
        assert!(input.validate().is_err());
    }
}
