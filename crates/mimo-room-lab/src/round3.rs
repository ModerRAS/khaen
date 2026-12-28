//! 全频混合录回。自检失败不准打分；低频成绩与全频状态分开写。
use std::{fs, path::Path};

use anyhow::Result;
use serde::Serialize;

use crate::adapt::{guard_fit, shorten_from_measurements, solve_from_measurements};
use crate::hybrid::{self, Diagnostics};
use crate::report::{run_self_check, CheckItem};
use crate::round2::{evaluate_frozen, Evidence};
use crate::scene::furnished_scene;
use crate::selection;

#[derive(Serialize)]
pub struct Trial {
    pub seed: u64,
    protocol: &'static str,
    duration_s: f64,
    failure_class: Option<&'static str>,
    simulator_self_check: &'static str,
    pub hybrid_self_check: &'static str,
    checks: Vec<CheckItem>,
    pub algorithm: &'static str,
    pub full_band: &'static str,
    real_room_effect: &'static str,
    unmeasured_positions: &'static str,
    irregular_room_cross_solver: &'static str,
    pub error: Option<String>,
    diagnostics: Option<Diagnostics>,
    pub evidence: Option<Evidence>,
}

pub fn run_declared_checks() -> Result<Vec<CheckItem>> {
    let mut checks = run_self_check()?;
    checks.extend(hybrid::physical_checks()?);
    Ok(checks)
}

fn check_status(checks: &[CheckItem], hybrid: bool) -> &'static str {
    let subset: Vec<_> = checks
        .iter()
        .filter(|c| {
            let is_hybrid = matches!(
                c.name.as_str(),
                "free_pressure"
                    | "image_paths"
                    | "occlusion"
                    | "off_axis"
                    | "angle_absorption"
                    | "transparent_join"
            );
            is_hybrid == hybrid
        })
        .collect();
    if subset.is_empty() {
        "NOT_RUN"
    } else if subset.iter().all(|c| c.status == "pass") {
        "pass"
    } else {
        "fail"
    }
}

pub fn run_experiment(first: u64, count: u64, root: &Path) -> Result<Vec<Trial>> {
    anyhow::ensure!(
        count > 0 && count <= 256 && first.checked_add(count - 1).is_some(),
        "种子范围非法，批量上限 256"
    );
    let checks = run_declared_checks()?;
    let lf_ok = check_status(&checks, false) == "pass";
    let hybrid_ok = check_status(&checks, true) == "pass";
    let passed = lf_ok && hybrid_ok;
    let mut results = Vec::new();
    for offset in 0..count {
        let seed = first + offset;
        let dir = root.join(format!("seed-{seed}"));
        fs::create_dir_all(&dir)?;
        let mut trial = Trial {
            seed,
            protocol: "hybrid gaussian + 2nd-order images / LF MIMO 20-150 Hz on deconvolved IR / trial-v1",
            duration_s: 0.18,
            failure_class: checks.iter().find(|c| c.status != "pass").map(|c| {
                if c.name.starts_with("tube_") {
                    "boundary"
                } else if matches!(
                    c.name.as_str(),
                    "free_pressure" | "image_paths" | "transparent_join"
                ) {
                    "grid"
                } else {
                    "source"
                }
            }),
            simulator_self_check: if lf_ok { "pass" } else { "fail" },
            hybrid_self_check: if hybrid_ok { "pass" } else { "fail" },
            checks: checks.clone(),
            algorithm: "NOT_RUN",
            // 任意形状尚无第二求解器，全频算法验收未声明，不得写通过。
            full_band: "NOT_RUN",
            real_room_effect: "NOT_RUN",
            unmeasured_positions: "NOT_RUN",
            irregular_room_cross_solver: "NOT_RUN",
            error: None,
            diagnostics: None,
            evidence: None,
        };
        if passed {
            let scene = furnished_scene(seed);
            fs::write(dir.join("scene.json"), serde_json::to_vec_pretty(&scene)?)?;
            trial.failure_class = Some("source");
            match hybrid::render(&scene, trial.duration_s).and_then(|(input, diagnostics)| {
                trial.diagnostics = Some(diagnostics);
                trial.failure_class = Some("interface");
                input.validate()?;
                fs::write(dir.join("input.json"), serde_json::to_vec_pretty(&input)?)?;
                trial.failure_class = Some("solve");
                let raw = solve_from_measurements(&input)?;
                let guarded = guard_fit(&input, &shorten_from_measurements(&input)?)?;
                let fir = selection::relative(&input, &raw, &guarded)?;
                trial.failure_class = Some("score");
                evaluate_frozen(&input, fir)
            }) {
                Ok(evidence) => {
                    trial.algorithm = if evidence.passes() { "pass" } else { "fail" };
                    trial.failure_class = (!evidence.passes()).then_some("solve");
                    trial.evidence = Some(evidence);
                }
                Err(err) => trial.error = Some(format!("{err:#}")),
            }
        } else {
            trial.error = Some("模拟器自检失败".into());
        }
        fs::write(dir.join("report.json"), serde_json::to_vec_pretty(&trial)?)?;
        results.push(trial);
    }
    Ok(results)
}

/// 只复查已经落盘、且能构成同一 SolveInput 的测量。缺合格多位置 IR 时保持 NOT_RUN。
pub fn review_existing_measurements(root: &Path) -> Result<OfflineReview> {
    let mut notes = Vec::new();
    let mut candidates = 0usize;
    let mut accepted = 0usize;
    if root.exists() {
        visit_json(root, &mut |path| {
            candidates += 1;
            match fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<crate::SolveInput>(&bytes).ok())
            {
                Some(input) => match input.validate() {
                    Ok(())
                        if input
                            .positions
                            .iter()
                            .any(|p| p.role == crate::PositionRole::Fit)
                            && input
                                .positions
                                .iter()
                                .any(|p| p.role == crate::PositionRole::Check) =>
                    {
                        accepted += 1;
                        notes.push(format!("{} 构成多位置 SolveInput", path.display()));
                    }
                    Ok(()) => notes.push(format!(
                        "{} 缺少拟合或检查位置，不能当作一次使用结果",
                        path.display()
                    )),
                    Err(err) => notes.push(format!("{} 未通过校验: {err}", path.display())),
                },
                None => notes.push(format!("{} 不是带原始位置的 SolveInput", path.display())),
            }
            Ok(())
        })?;
    } else {
        notes.push(format!("{} 不存在", root.display()));
    }
    if accepted == 0 {
        notes.push(
            "没有同一批次、可追溯且含拟合/检查位的合格 IR，离线复查保持 NOT_RUN。单位置扫频不得混成多位置结果。"
                .into(),
        );
    }
    Ok(OfflineReview {
        status: if accepted == 0 { "NOT_RUN" } else { "ready" },
        candidates,
        accepted,
        notes,
    })
}

fn visit_json(root: &Path, f: &mut impl FnMut(&Path) -> Result<()>) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            visit_json(&path, f)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("json") {
            f(&path)?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
pub struct OfflineReview {
    pub status: &'static str,
    pub candidates: usize,
    pub accepted: usize,
    pub notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_checks_cannot_be_marked_pass() {
        let checks = vec![CheckItem {
            name: "free_pressure".into(),
            status: "fail".into(),
            detail: "x".into(),
        }];
        assert_eq!(check_status(&checks, true), "fail");
        assert_eq!(check_status(&checks, false), "NOT_RUN");
    }

    #[test]
    fn missing_measurement_directory_stays_not_run() {
        let review =
            review_existing_measurements(Path::new("target/mimo-room-lab/no-such-irs")).unwrap();
        assert_eq!(review.status, "NOT_RUN");
        assert_eq!(review.accepted, 0);
    }
}
