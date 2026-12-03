## 1. 归因与验证

- [ ] 1.1 逐文件核对 dirty diff 归属（20 文件 + `src/utils/fd_limits.rs` + 归档目录删除），确认全部属于本 change 主题；不确定项单独列出
- [ ] 1.2 运行 `cargo test`（重点 `subagent_*`、`session_manager`、`fd_limits` 相关），确认现有实现通过
- [ ] 1.3 核对 README/README.zh.md 与 `settings.json.template` 的 timeout/配置表一致性

## 2. 提交与收尾

- [ ] 2.1 提交①：subagent 投递/健康/transcript 链路（subagent_loop、subagent_health、task*、rlm/pipeline、run_script）
- [ ] 2.2 提交②：session_manager + fd_limits + Cargo.toml/main.rs/utils 装配
- [ ] 2.3 提交③：README 配置表 + tool-call-natural-language 归档目录删除收尾
- [ ] 2.4 用户决策：`subagent-result-delivery-timing` 与本 change 的归档顺序

## 3. 收口

- [ ] 3.1 工作区干净（png 除外），`git status` 复核
- [ ] 3.2 进入 Comet verify 阶段
