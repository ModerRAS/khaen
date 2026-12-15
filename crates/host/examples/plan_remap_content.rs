//! plan_remap_content —— 把方案 content 段的输入宽度与 fold 源槽位重映射到设备实际 AES67 布局
//! （系数/折叠滤波器/矩阵/保护/路由一律不动；只改 content.in_channels 与每条 fold 的 src）。
//!
//! 为什么需要：`PlanGraph::compile` 要求 `content.in_channels == engine.input_channels`；
//! 音频线离线生成的 MIMO 方案以 5 个内容通道（src 0..4）表达，而 N150 生产引擎 input_channels=22，
//! AES67 输入文件把 NSP 流放在 slots 3..10、Zidoo 放在 11..18——所以设备版方案要 `in_channels=22`、
//! folds 的 src 映射到真实槽位（如 0..4 → 3..7）。
//!
//! 用法：`plan_remap_content <in.plan> <out.plan> <new_in_channels> <src_map_csv>`
//! 例：`plan_remap_content mimo-b128.plan mimo-b128-dev22.plan 22 3,4,5,6,7`
//! （旧 src i → 新 src = map[i]；旧 src 超出 map 长度则报错。）

use std::path::Path;
use std::process::ExitCode;

use khaen_core::plan::Plan;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 4 {
        eprintln!("用法: plan_remap_content <in.plan> <out.plan> <new_in_channels> <src_map_csv>");
        return ExitCode::from(2);
    }
    let new_in: u16 = match args[2].parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("new_in_channels 必须是正整数: {}", args[2]);
            return ExitCode::from(2);
        }
    };
    let map: Vec<u16> = match args[3]
        .split(',')
        .map(|part| part.trim().parse::<u16>())
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(v) if !v.is_empty() => v,
        _ => {
            eprintln!("src_map_csv 必须是逗号分隔的槽位号: {}", args[3]);
            return ExitCode::from(2);
        }
    };
    let bytes = match std::fs::read(Path::new(&args[0])) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("读不到 {}: {e}", args[0]);
            return ExitCode::from(2);
        }
    };
    let mut plan = match Plan::decode(&bytes) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("解码失败: {e}");
            return ExitCode::from(2);
        }
    };
    let (old_in, fold_count) = {
        let Some(content) = plan.content.as_mut() else {
            eprintln!("方案里没有 content 段");
            return ExitCode::from(2);
        };
        let old_in = content.in_channels;
        for fold in content.folds.iter_mut() {
            let Some(&mapped) = map.get(fold.src as usize) else {
                eprintln!(
                    "fold src {} 超出 src_map 长度 {}（旧 in_channels={old_in}）",
                    fold.src,
                    map.len()
                );
                return ExitCode::from(2);
            };
            fold.src = mapped;
        }
        content.in_channels = new_in;
        (old_in, content.folds.len())
    };
    let out = match plan.encode_checked() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("编码失败: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = std::fs::write(&args[1], &out) {
        eprintln!("写不到 {}: {e}", args[1]);
        return ExitCode::from(1);
    }
    println!(
        "content in_channels {old_in} -> {new_in}；folds {} 条 src 映射 {:?}；{} 字节 -> {}",
        fold_count,
        map,
        out.len(),
        args[1]
    );
    ExitCode::SUCCESS
}
