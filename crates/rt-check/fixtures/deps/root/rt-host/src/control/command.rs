//! fixture：块边界命令模块（[scan]）——被 bridge 用 super::command 引用是合法的。

pub struct Command;

pub fn run() -> Command {
    Command
}
