//! plan_set_block —— 复制一份方案文件并改写 `block_size`（低延迟档试 block 64 用；不改任何系数）。
//!
//! 为什么单独一个示例：`PlanGraph::compile` 要求 `plan.block_size == block_frames`，
//! 低延迟档（E）要在同一张图上试 block 64，就需要一份 block_size=64 的方案副本。
//! 不改系数、不改路由；是否仍满足准入/延迟由调用方再用 `plan_admit` / `plan_probe` 验证。
//!
//! 用法：`cargo run -p khaen-host --offline --example plan_set_block -- <in.plan> <out.plan> <block_frames>`

use std::path::Path;
use std::process::ExitCode;

use khaen_core::plan::Plan;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        eprintln!("用法: plan_set_block <in.plan> <out.plan> <block_frames>");
        return ExitCode::from(2);
    }
    let block: u32 = match args[2].parse() {
        Ok(value) => value,
        Err(_) => {
            eprintln!("block_frames 必须是正整数: {}", args[2]);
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
    let old = plan.block_size;
    plan.block_size = block;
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
        "block_size {old} -> {block}：{} 字节（系数/路由未改）-> {}",
        out.len(),
        args[1]
    );
    ExitCode::SUCCESS
}
