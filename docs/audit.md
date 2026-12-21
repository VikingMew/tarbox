# 文件审计与验收

## 写入保证

普通文件的数据库变更与启用的成功审计在同一 PostgreSQL 事务中提交。覆盖创建、写入、复制、重命名、删除、目录变更、chmod 和 chown，以及数据库内的组合挂载写入。HTTP 检查点、层切换、合并和删除镜像也复用事务内写入。插入审计行失败时这些变更回滚。REST 管理服务单独记录租户创建和删除。新行保留原始身份、操作、时间、路径和结果，历史行禁止修改。

读取、操作失败和 FUSE 回调使用有界异步队列。队列满时等待可用容量。同步确认调用等待提交，批量入口 record 在入队后返回，flush 等待此前的批次，shutdown 关闭入口并排空队列。只重试连接池获取超时、序列化冲突和死锁，避免在提交结果未知时重复写入。永久失败会使当前写入器健康状态变为失败，触发错误日志并增加失败计数。进程异常退出时尚未提交的异步事件仍有丢失风险。

Host 直写不能随 PostgreSQL 回滚。收到审计失败时先核对宿主机结果，再决定是否重试。FUSE 的 fuse.* 记录表示内核回调结果，与文件操作行分开统计。失败回调记录 errno、UID、GID、PID 和耗时，无法解析时以 inode 标识代替路径。full 和 debug 同时记录成功回调。挂载配置、发布管理和直接 SQL 的管理证据需配合 [pgAudit](../deploy/postgres/README.md)。普通文件日志没有受控账本的哈希链、时间校验和保全策略。受监管业务使用[受控记录服务](records.md)。

## 配置

把 TARBOX_AUDIT_CONFIG 指向[示例 TOML](../config/audit.toml)。每个写入器初始化时读取配置，修改后重启服务。TARBOX_AUDIT_LEVEL 和 TARBOX_AUDIT_READ_RATE 覆盖全局缺省值。rules 按顺序取第一条匹配，支持 tenant_id、绝对路径和目录前缀 /*，规则中的 rate 覆盖操作采样率。

| 级别 | 增加的事件与信息 |
| --- | --- |
| none | 关闭普通日志，发布挂载仍强制记录核心操作 |
| basic | 数据和元数据变更、失败操作 |
| standard | 成功读取、目录枚举，默认级别 |
| full | stat、FUSE 成功回调、写前写后哈希与文本增删改统计 |
| debug | 微秒计时 |

text_diff 控制普通审计中的文本统计。新旧内容任一超过 max_diff_bytes 就跳过该统计。底层 COW 的版本元数据独立维护。采样只影响成功的 read、list 和 stat。默认全量。sampling.per_second 可限制每个写入器的成功读取采样数量。sampling.smart_window_ms 默认为 0，设为 1 到 60000 时对同一主体、路径和操作保留窗口首尾，优先于概率与限速。审计要求逐次记录时保持默认值。异步批次默认最多 256 条，窗口 2 毫秒，队列容量 8192。不得用概率丢弃失败或写入事件。

## 查询和运维

```bash
tarbox --tenant demo audit query --path '/reports/%' --operation write --time-range 24h
tarbox --tenant demo audit stats --group-by path --bucket hour --time-range 24h
tarbox --tenant demo audit stats --anomalies --time-range 24h
tarbox --tenant demo audit export --format json --output events.json
tarbox --tenant demo audit export --format csv --output events.csv
tarbox --tenant demo audit watch --filter operation=write
tarbox --tenant demo audit cleanup --before 2025-01-01T00:00:00Z --dry-run
```

原有 audit --limit 100 仍可用。查询默认返回最近 100 条 JSON Lines。导出默认覆盖整个选定范围，只创建新文件，CSV 提供完整事件 JSON。按时间和日志 ID 翻页，并发提交时应以冻结时间段复核。watch 与 HTTP SSE 使用 PostgreSQL LISTEN/NOTIFY，仅用于实时观察，断开后通过持久日志补查。可按 operation、uid、success 过滤。

聚合可按 operation、path、uid、actor 或 agent 分组，agent 取上游来源和主体。时间桶支持 minute、hour、day。结果最多 1000 组，包含事件数、字节总量、失败数和耗时统计。异常筛查按主体和分钟统计，删除或失败至少 10 次、访问至少 100 个不同路径、文本变动至少 1000 行时列为候选。阈值用于排查，不自动阻断请求。

[REST 接口](rest.md)提供 /audit/metrics 的 Prometheus 文本和 /system/status 中的写入器健康状态。监控 tarbox_audit_events_total、tarbox_audit_dropped_total、tarbox_audit_write_latency、tarbox_audit_batch_size 和 tarbox_audit_queue_size。发生丢失、持续积压或写入异常时检查数据库连接、分区和权限。

先运行 tarbox init。用 create_audit_log_partition 提前建立未来月份。cleanup 默认要求显式选择 --dry-run 或 --archive。按批准的保留期限备份并核对候选后，维护账号可用 --archive 代替 --dry-run。PostgreSQL 在独占锁内复查整月、记录时间和租户归属，跳过跨租户分区及空分区，使用 DETACH PARTITION 将符合条件的月份从在线查询移出。归档表保留原名 audit_logs_YYYY_MM，禁止插入、更新、删除和截断。归档不释放磁盘空间。限制表所有者和特权账号，监控锁等待，跨租户月份交由部署方统一保留。普通应用账号不应具有分区 DDL 权限。

## 验证

在可创建测试库的独立 PostgreSQL 实例上设置 DATABASE_URL。运行 scripts/audit-coverage.sh 需要当前 Rust 工具链的 llvm-tools-preview。脚本分别测量单元、集成和合并行覆盖率，报告保存在终端打印的目录。审计统计 src/audit.rs、src/audit/、src/storage/audit.rs 和 src/cli/audit.rs。REST 统计 src/api.rs 和 src/api/。文件系统、FUSE 和数据库行为另由集成与环境测试验证。

用 TARBOX_BENCH_DATABASE_URL 指向新的独立空库，运行 cargo bench --locked --bench audit_benchmark。基准写入 10 万条带身份元数据的读取事件，包含 PostgreSQL 分区、索引、触发器和最终提交，核对总数和不同事件标识数。P99 衡量异步入队。每行大小按 PostgreSQL 行数据统计，不包含索引、WAL 和备份。结果仅反映本地测试负载。
