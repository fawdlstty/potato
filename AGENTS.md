# potato 项目 design.md 维护规则

本项目在项目根目录维护 `design.md`，约定如下：

1. 格式：按业务语言分模块说明"是什么、干什么用"，每个条目末尾标注来源：
   - `（用户要求）`：主人明确提出的结论，不得擅自改动；
   - `（AI 演绎）`：AI 基于仓库现状归纳或推理的内容，主人指出有误时随时修正收敛。
2. 精炼原则：每条一两行说清当前口径；不堆叠历史演进、修改日期、批次流水；
   此类过程信息由 git 历史与专项文档承载。
3. 维护时机：新增/修改功能、主人纠正 design.md 内容、发现内容膨胀时随会话更新收敛。
4. 边界：演绎只以主人要求为边界补全，不改已确认结论。

# potato 项目改动验收规则

1. 每次改动代码内容后，一概要求以下两条命令执行成功，缺一不可（用户要求）：
   - `cargo test --features full`
   - `cargo +nightly clippy --features full --all-targets -- -D warnings`
2. 任一命令失败时必须修复后重跑，全部通过才算改动完成（用户要求）。
3. 为避免"本地全过、GitHub CI 报错"，改动涉及 server/测试/features 时另需跑
   CI 等价命令（2026-11-26 主人要求，复刻 .github/workflows/rust.yml 全部步骤）：
   - `cargo test`（默认 features，复刻 msrv job 测试步骤；MSRV 已定为
     1.100 = 最新 stable，stable 未漂移时直接 `cargo test` 即精确复刻，
     漂移后用 `cargo +1.100.0 test`，工具链未装时 `rustup toolchain install 1.100 --profile minimal`）
   - `cargo check -p potato --lib --no-default-features`（复刻 no_std lite 检查步骤）
