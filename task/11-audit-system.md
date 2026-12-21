# Task 11: 审计系统

## 状态

**✅ 已完成**。操作方法见[审计运维及验收](../docs/audit.md)，受控证据链见 [Spec 19](../spec/19-alcoa-compliance.md)。本任务采用数据库事务、Tokio、PostgreSQL 通知和现有服务，按连接池共享写入器。以下为实施与验收对照。

## 目标

实现完整的审计系统，在 Task 06 (数据库层) 的基础上，增加：
- **异步批量写入**: 内存队列 + 后台批量插入
- **审计级别控制**: none/basic/standard/full/debug 五级
- **采样策略**: 高频操作智能采样
- **查询接口增强**: 行为分析、聚合查询、时间序列
- **实时流式审计**: 支持订阅和过滤
- **文本文件变化追踪**: 行级diff统计
- **FUSE层集成**: 自动记录所有文件操作

**注意**: Task 06 已实现审计日志的数据库表、基础CRUD和分区管理，本任务实现审计的业务逻辑和高级功能。

## 优先级

**P1 - 高优先级**

审计系统是 Tarbox 的核心特性之一，对 AI Agent 的行为追踪和分析至关重要。

## 依赖

- Task 06: 数据库层高级功能 ✅ (audit_logs表、分区管理)
- Task 05: FUSE 接口 ✅ (需要在 FUSE 层集成审计)
- Task 08: 分层文件系统 ✅ (需要审计层操作)

## 依赖的Spec

- **spec/03-audit-system.md** - 审计系统完整设计（核心）
- spec/02-fuse-interface.md - FUSE层集成点
- spec/04-layered-filesystem.md - 层操作审计
- spec/10-text-file-optimization.md - 文本文件变化追踪
- spec/07-performance.md - 性能优化策略

## 实现内容与测试证据

| 能力 | 实现及验证 |
| --- | --- |
| 五级审计、租户与路径规则 | [配置](../src/audit/config.rs)、[TOML](../config/audit.toml)。config_rules 测试优先级、操作采样和无效配置 |
| 队列、批量写入、提交确认 | [写入器](../src/audit/queue.rs) 使用 Tokio 有界队列，按数量或超时写入。record、record_sync、flush、shutdown 支持不同确认时点。重试已确认回滚的瞬态错误。queue_backpressure_flush_and_shutdown 以两个队列槽位验证 2049 个不同事件 |
| 满载与采样 | [采样器](../src/audit/sampler.rs) 实现随机、每秒限速和读窗口首尾合并。遵循无静默丢失原则，满载时阻塞，禁用原设计中的队满丢弃。失败、变更、跨租户发布访问豁免读取采样。smart_sampler、timed_sample_and_flush_preserve_tail 验证定时器与刷新 |
| 事务与文本变化 | [文件操作](../src/fs/operations.rs)、[组合读写](../src/composition/io.rs)、[COW](../src/layer/cow.rs)。按连续变更段计算增删改和新旧行数。rollback_includes_namespace_and_content、mount_atomicity_and_text、checkpoint_failure_rolls_back 注入审计失败并验证回滚 |
| 查询与分析 | [查询构建器](../src/audit/query.rs) 支持时间、路径、操作、文本变化、顺序和游标。支持路径访问频率、主体和用户行为、时间桶、计数、总量、耗时和异常筛查。rules_sampling_and_analysis、error_contract_and_analysis 验证过滤与结果 |
| 实时监控 | PostgreSQL LISTEN/NOTIFY 为不同进程提供订阅，[SSE](../src/api.rs) 与 CLI 共用租户限定的通知解析。layer_http_and_stream 检查实时推送。断线用持久日志补查 |
| FUSE 集成 | [适配器](../src/fuse/adapter.rs) 和 [后端](../src/fuse/backend.rs) 记录内核身份、执行时间及错误码。captured_operation 验证回调失败，[真实挂载测试](../tests/fuse_mount_e2e_test.rs) 验证实际操作与身份 |
| CLI 与保留期 | [CLI](../src/cli/audit.rs) 提供 query、stats、watch、export 及 cleanup。command_line 验证旧参数、查询、聚合、JSON 和 CSV，archive_only_complete_tenant_months 检查试运行、跨租户保护与归档不可变性。按不可变要求将过期月份移出热表，保留只读归档 |
| 监控 | [Prometheus](../src/audit/metrics.rs) 计数、积压、失败、批量大小和延迟。/system/status 提供健康状态。failed_worker_never_acknowledges 验证写入失败不会误报成功 |

## 实测结果

2026-12-19 在 Rust 1.100.1、PostgreSQL 18.7 的本地独立数据库中执行。审计覆盖率按 src/audit.rs、src/audit/、src/storage/audit.rs、src/cli/audit.rs 的 LLVM 可执行行统计。不同构建的可执行行数有差异。运行 [scripts/audit-coverage.sh](../scripts/audit-coverage.sh) 可复查门槛。

| 口径 | 通过行数 | 行覆盖率 |
| --- | --- | --- |
| 单元测试 | 818 / 1162 | 70.40% |
| 集成测试 | 804 / 934 | 86.08% |
| 合并 | 1081 / 1162 | 93.03% |

[基准程序](../benches/audit_benchmark.rs) 使用带索引和通知触发器的正式迁移。原动态 SQL 复测曾降至 49,240 条/秒。换用固定 SQL 与 PostgreSQL 数组批量插入后，开启 fsync 和 synchronous_commit 连续测试三个空库。每轮核对入库总数与不同事件标识数，均为 100,000。平均事件行大小 268 字节，不包含索引、WAL 和备份。查询耗时单位为毫秒。异步入队 P99 与持久化耗时分开测量，吞吐包含最终提交。

| 轮次 | 每秒提交事件 | 入队 P99 | 简单查询 | 聚合 | 分析 |
| --- | --- | --- | --- | --- | --- |
| 1 | 85,038 | 1.164 µs | 4.080 | 64.459 | 31.557 |
| 2 | 93,899 | 1.161 µs | 3.902 | 61.784 | 30.528 |
| 3 | 92,428 | 1.169 µs | 4.155 | 66.168 | 30.748 |

最终版本另用新库复测，100,000 条全部入库且标识互异，吞吐为每秒 84,591 条，异步入队 P99 为 1.223 µs，简单查询 4.042 ms，聚合 61.935 ms，分析 36.414 ms。

测试入口包括 [审计系统](../tests/audit_system_integration_test.rs)、[仓储](../tests/audit_e2e_test.rs)、[REST](../tests/rest_audit.rs) 和 [FUSE](../tests/fuse_mount_e2e_test.rs)。以上数据只覆盖本地测试负载。Host、异步队列和受控记录边界见[操作指南](../docs/audit.md)。

## 性能目标

根据 spec/03-audit-system.md：

- **写入性能**:
  - 峰值吞吐: 50k events/s
  - P99 延迟: <10ms (异步)
  - 队列深度: <10k events

- **查询性能**:
  - 简单查询: <100ms
  - 聚合查询: <1s
  - 复杂分析: <10s

- **存储**:
  - 每事件大小: ~500 bytes
  - 每天 1M 操作: ~500MB/day
  - 90 天保留: ~45GB

## 验收标准

### 核心功能
- [x] 审计级别配置系统实现
- [x] 异步批量写入正常工作
- [x] 队列满载策略正确执行
- [x] 采样策略正确工作
- [x] 文本变化追踪准确
- [x] 高级查询接口完整
- [x] 实时流式审计可用
- [x] FUSE 层集成完成
- [x] CLI 工具完整

### 质量标准
- [x] 单元测试覆盖率 >55%
- [x] 集成测试覆盖率 >25%
- [x] 总覆盖率 >80%
- [x] 性能测试达标
- [x] cargo fmt 通过
- [x] cargo clippy 无警告
- [x] 所有测试通过

### 性能标准
- [x] 异步写入吞吐 >50k events/s
- [x] P99 延迟 <10ms
- [x] 简单查询 <100ms
- [x] 高负载下无丢失（在队列容量内）

## 未实现内容（推迟到未来）

以下功能不在本任务范围，推迟到未来需求明确时：

- **智能分析**: 机器学习识别异常行为
- **分布式追踪**: OpenTelemetry 集成
- **复杂告警**: CEP (复杂事件处理)
- **审计日志加密**: 敏感信息加密存储
- **审计可视化**: Web UI、时间线、关系图
- **多渠道通知**: 邮件、Webhook、Slack

## 参考资料

- spec/03-audit-system.md - 完整设计文档
- PostgreSQL 分区表最佳实践
- Tokio async patterns
- similar crate 文档（文本 diff）
- Prometheus 最佳实践
