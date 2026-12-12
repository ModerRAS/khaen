//! fixture：块线程侧桥（[scan]）——use super::command::X 的依赖目标是 command.rs（[scan]），
//! 不是父模块 control/mod.rs（[exclude]）：最深一个真实存在的模块文件才算依赖目标。

use super::command::Command;

pub fn poll() -> Command {
    super::command::run()
}
