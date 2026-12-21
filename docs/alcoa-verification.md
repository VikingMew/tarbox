# ALCOA++ 开发验证记录

2026-12-19。对应 [Spec 19 第 7 节](../spec/19-alcoa-compliance.md#7-验证与验收)。设计基线之后的实现位于 [受控服务](records.md) 和 [归档工具](record-archive.md)。下表记录自动化验证范围，供质量评审逐项追踪。生产放行仍须按实际用途独立批准。

## 覆盖范围

受控业务仅通过独立的 `serve-records` 访问。普通文件、FUSE、WASI、CSI、普通租户管理和层操作不会为旧数据补造受控历史。两套服务中相同名称的路径不代表同一个记录。部署方应在独立数据库和账号下提供受控服务，避免用户误把普通文件当成受控原件。禁止向业务客户端授予直接写库和建表权限。

下表中的测试名来自 [regulated_records.rs](../tests/regulated_records.rs)。[rest_audit.rs](../tests/rest_audit.rs) 只佐证普通文件服务的事务、隔离、缓存和审计行为。

| 编号与原则 | 可复现的证据 | 放行前仍需验证 |
|---|---|---|
| A01 可归因 | gateway_boundary、ambiguous_grant_fails_closed、migrate_personal_credentials_to_grants 和 upstream_identity_is_gateway_only 验证网关信任、授权歧义、旧凭据迁移与直连隔离。policy_and_ingress、lifecycle、retired_signing 和 retire_populated_keys 覆盖策略固定摘要、撤销、租户隔离、旧接口拒绝和历史证据迁移 | 实名核验、IdP 生命周期、设备绑定、账号共享防控 |
| A02 清晰可读 | independent_archive 校验 JSONL、CSV、原始字节和可选 PDF | 大批量、多语言字形、原生动态记录重放和独立签收 |
| A03 同步记录 | failure_injection、clock_supervision、missed_clock_heartbeat 覆盖事务失败、偏差、失联及独立复核 | 现场授时源可信性、真实进程崩溃与网络分区、监控告警时限 |
| A04 原始性 | lifecycle、sealed_snapshot_and_bidirectional_lineage 覆盖原件、更正、墓碑和追加式恢复 | 原始仪器交接、迁移时来源与缺口记录。当前受控接口接收完整字节 |
| A05 准确性 | failure_injection、scheduled_scrub 覆盖损坏检测、巡检失败和内容阻断 | 业务单位与范围、源测量准确性、巡检频率、调查和纠正流程 |
| A06 完整性 | policy_and_ingress、rollback_pointer_and_interrupted_attempt 覆盖入口拒绝、未决尝试和指针回滚 | 代理与数据库双通道对账、入口不可用期间的缺口及客户端传输中断 |
| A07 一致性 | lifecycle 的并发更正和重试，sealed_snapshot_and_bidirectional_lineage 的快照成员核验 | 生产并发量、跨月故障、跨库及组合挂载。受控快照拒绝启用的组合挂载 |
| A08 持久性 | legal_hold_survives_rename_and_needs_independent_release、retention_never_shortens_and_survives_rollback 验证多项保全、双人解除与留存限制 | 外部 WORM 锁、密钥保全、法定保留期限、处置授权与销毁证据。实现不自动销毁 |
| A09 可用性 | disaster_recovery 检查 pgAudit 回滚日志、加密全量与增量备份、WAL 定点恢复，核对独立见证、控制摘要及内容，拒绝错误密钥或状态 | 异地恢复、旧备份补齐、长期密钥轮换、批准的 RTO 和 RPO |
| A10 可追溯 | independent_archive、sealed_snapshot_and_bidirectional_lineage 覆盖固定摘要、见证回滚、内容损坏、快照及双向血缘 | 独立管理的见证方、长期留存、数据库及归档管理员同时失陷的演练 |

## 复现

准备一次性 PostgreSQL 测试实例并设置 DATABASE_URL，使用独立的测试管理员身份。时钟测试在事务中模拟另一登录账号。禁止在业务库执行。真实挂载测试要求可用的 Linux FUSE。其他依赖见[归档与恢复](record-archive.md)。

```bash
cargo run --locked -- init
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
TARBOX_TEST_PDF=1 cargo test --locked --all-features --no-fail-fast
cargo test --locked --all-features -- --ignored --test-threads=1
cargo audit --deny warnings
```

Rust 1.100.1 和 PostgreSQL 18.7 本地验证通过全特性测试 722 项，另行串行通过 14 项，含真实挂载、巡检、pgAudit 和 pgBackRest 定点恢复。默认特性通过 721 项，与全特性测试重叠。格式和严格 Clippy 检查通过。Rust 业务代码及 SQLx 已迁至 time，Cargo.lock 不含 chrono。cargo audit --deny warnings 检查 328 个依赖，无警告和已知漏洞。普通文件审计的回滚、覆盖率与性能见 [Task 11](../task/11-audit-system.md)。正式验证需记录现场依赖、配置、操作账号和恢复指标。
