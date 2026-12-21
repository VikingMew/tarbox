# 20. 外部组件组合与自研边界

2026-12-19 已采用首选自管组合并完成隔离演练。适用于 [Spec 19](19-alcoa-compliance.md) 的实现和普通文件服务。原则是最小化长期维护量，优先使用部署方已有能力，按需补缺。

## 身份由上游提供

账号、登录、会话管理和用户凭据的签发与撤销由已有业务系统或宿主平台负责。Tarbox 不接入 OAuth/OIDC，不要求部署身份服务。Tarbox 使用可信来源提供的主体标识，检查租户、资源范围及操作权限，记录归因所需的最少信息。

- FUSE 复用内核请求凭据。服务或 Agent 代用户操作时，区分实际执行者与上游确认的委托人。
- 普通 REST 直连只识别服务入口，网关模式在文件审计中记录上游主体。不得把共享密钥、客户端自报的请求头或请求体当作个人身份证明。
- [受控记录](../docs/records.md#上游身份接入)要求可信网关提供已验证的租户、来源和主体。record_grants 只管理访问授权，沿用历史主体标识。缺少可信映射或匹配多项授权时拒绝操作。


## 部署选择

下面各行是替代方案，每个环境只选一行。

| 环境 | 首选组合 | 省去的工作 | 接入成本与边界 |
|---|---|---|---|
| 当前 Compose 或自管 PostgreSQL | [pgAudit](https://github.com/pgaudit/pgaudit) + [pgBackRest](https://pgbackrest.org/user-guide.html) + 已有日志采集和cron | SQL 审计、增量备份、WAL 归档、时间点恢复和调度器 | 需匹配 PostgreSQL 主版本、预加载扩展并重启，备份方需访问数据目录和独立仓库。开发环境继续允许原生 PostgreSQL |
| 新建、自管 Kubernetes 数据库 | [Percona Operator](https://docs.percona.com/percona-operator-for-postgresql/latest/operator.html) 的 pgAudit 和 pgBackRest 配置 + [CronJob](https://kubernetes.io/docs/concepts/workloads/controllers/cron-jobs/) | 复用 Operator 管理数据库和备份计划，复用集群调度 | 增加 Operator 及其升级责任。仅运行 CSI 驱动不要求安装数据库 Operator |
| 已有 CloudNativePG | [托管 pgAudit 配置](https://cloudnative-pg.io/documentation/current/postgresql_conf/) + [Barman Cloud 插件](https://cloudnative-pg.io/plugin-barman-cloud/docs/intro/) + CronJob | 复用在线物理备份、WAL 归档和恢复 | 核对镜像是否带扩展、插件与集群版本。无需叠加 pgBackRest |
| 已有 AWS 托管数据库 | [RDS PostgreSQL + pgAudit + CloudWatch Logs](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_LogAccess.Concepts.PostgreSQL.html) + [RDS 时间点恢复](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/USER_PIT.html) | 免维护物理备份进程、日志搬运程序及数据库宿主机 | 核对区域、费用、保留期和扩展版本。恢复至新实例后执行独立对账。业务证据另行归档 |

## 已实施范围

[独立部署](../deploy/postgres/README.md) 提供匹配 PostgreSQL 16 的镜像、扩展初始化、对象权限、加密仓库、WAL 归档和两个账号的 cron 模板。[开发库](../docker-compose.yml) 保持原样。Kubernetes 和云数据库仍为备选。

| 组件 | 负责 | 保留的业务逻辑 |
|---|---|---|
| pgAudit 和现有日志平台 | DDL、角色变化及关键表写入尝试、采集和检索 | [普通文件审计](../src/audit.rs)保留请求身份、路径、操作级别和哈希差异。[受控账本](../src/records/ledger.rs)保留原因、版本和事务结果。SQL 日志无法还原所有业务语义 |
| pgBackRest | 替换自编备份脚本，承担加密全量与增量备份、过期策略和 WAL 定点恢复 | [恢复核验](../src/records/archive/recovery.rs)对账独立回执、保全和控制状态 |
| cron 与 flock | 调度和互斥，移除常驻轮询 | 单次 anchor 和[巡检请求](../scripts/record-scrub.sh)。证据库与备份分离，独立留存最新摘要 |

不提供签名、签署密钥管理或 TSA。迁移和旧回执边界见[恢复手册](../docs/record-archive.md)。[故障演练](../tests/fixtures/pgbackrest.sh)使用正式配置在临时集群执行，验证结果见[对照表](../docs/alcoa-verification.md)。上线前另测日志平台断连、日志增量、写入 P95、异地恢复、保留期和告警。按 [pgAudit 限制](https://github.com/pgaudit/pgaudit#caveats) 单独约束超级用户。
