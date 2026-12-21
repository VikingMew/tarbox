# 受控记录接口开发指南

这是 [Spec 19](../spec/19-alcoa-compliance.md) 的开发实现，供隔离环境验证。受控记录与普通文件使用独立命名空间。[普通文件](audit.md)有独立的事务内成功审计，启用受控服务不会自动生成受控版本或证据链。禁止以此版本替代经过验证的受监管系统。

## 准备

用 `tarbox init` 应用迁移。使用独立测试库，按 [集成测试 setup](../tests/regulated_records.rs) 建立测试租户、策略和主体。策略缺省关闭，未配置时全部拒绝。测试中设置的容量和有效期仅为夹具参数。启用策略后外键阻止删除租户。当前没有清除受控数据的管理接口。

## 上游身份接入

`POST /records` 仅在独立受控服务提供。业务系统或现有网关完成登录、验证用户或工作负载、确认委托及租户权限。Tarbox 不签发个人令牌，不连接 OAuth 或 OIDC。网关到服务使用独立的 `TARBOX_RECORD_GATEWAY_TOKEN`，由部署方注入至少 32 个可打印、无空格的高熵 ASCII 字符。按租户、服务和环境隔离密钥。明文 HTTP 仅限回环地址，远程链路使用 TLS，限制只有网关可连接。

**网关必须删除客户端的 Authorization 和所有 X-Tarbox-* 头，再根据验证结果重新设置。** 禁止把网关密钥发给终端用户。密钥持有者能够代表该租户的任一获授权主体。以下为网关到服务的请求头约定。

| 请求头 | 来源与含义 |
|---|---|
| Authorization | Bearer 加空格和服务专用网关密钥 |
| X-Tarbox-Tenant | 服务绑定的租户 UUID |
| X-Tarbox-Issuer | 已验证的身份来源标识 |
| X-Tarbox-Subject | 来源内稳定且不复用的主体标识 |
| X-Tarbox-Session | 可选的非敏感会话引用，禁止传会话密钥 |
| X-Tarbox-Delegated-By | 委托人的非零主体 UUID，Agent 必填，必须匹配授权 |

身份字段限 1 至 256 个可打印 ASCII 字符，不得包含空格或逗号，禁止重复。角色由数据库授权决定。网关负责在上游撤权后停止转发。Tarbox 在尝试和执行时均核对授权及固定策略。只允许唯一有效授权，缺失、过期、撤销或重叠均拒绝。下例由授权管理方执行，使用上游提供的稳定标识。主体 UUID 应在租户内唯一、跨会话稳定，禁止多人共用。

```sql
INSERT INTO record_grants
  (grant_id,tenant_id,issuer,subject,display_name,principal_id,kind,
   delegated_by,access_role,expires_at)
VALUES (gen_random_uuid(),$1,$2,$3,$4,$5,$6,$7,$8,$9);
```

kind 可为 user、service、agent。access_role 可为 writer 或 reviewer。授权截止时间限制资源访问。会话的有效性由上游检查。禁止将请求中的角色、显示名或凭据直接写入授权表。

### 从个人凭据升级

1. 停止旧服务，备份数据库，保存升级前的恢复检查点。核对现有 issuer、subject、principal_id、委托和角色与上游一致。
2. 运行 `tarbox init`。迁移 20261219000015 把 record_credentials 改为 record_grants，原 credential_id 成为 grant_id。保留权限、授权到期和撤销状态，删除个人令牌摘要与会话列。旧个人令牌无法直连，新旧服务不可共用此模式。回退需要升级前备份。
3. 清理同租户、来源、主体及委托人下重叠的有效授权。保留历史事件，不改写旧凭据引用。配置网关并核验允许与拒绝路径，重新生成恢复检查点。旧检查点使用对应版本验证。

## 发布策略与启动

一个受控服务实例只服务一个租户的一类记录。部署人员准备 record_policy、record_anchor_policy 和 record_clock_policy，分别配置唯一策略 UUID 与历史容量、最大投递时延与积压量、受管来源名称数组与偏差及失联阈值。把 enabled 保持为 false，直至配置和审批完成。发布账号与服务账号分离，管理员 UUID 由部署方核实。数据库记录发布账号，独立配置渠道固定策略摘要。以下命令在有相应最小权限的不同账号下执行。

```bash
tarbox policy-message --tenant-id "$TENANT_ID" --administrator "$ADMIN_ID" \
  --record-class "$CLASS" --expires-at "$EXPIRES" > policy.json
# 独立核对时间、租户、类别、管理员、代次和全部阈值，独立保存 sha256sum policy.json 的输出
tarbox publish-policy --message policy.json
# 从独立批准记录获取 POLICY_PIN，并与发布输出及 sha256sum policy.json 比对
# 使用部署方的秘密管理工具向服务进程注入 TARBOX_RECORD_GATEWAY_TOKEN
tarbox serve-records --tenant-id "$TENANT_ID" --policy-pin "$POLICY_PIN"
```

EXPIRES 是带时区的时间。保留规范化消息原件，不做美化或追加换行。发布后按授权启用策略。默认监听 127.0.0.1:8081。每次请求复核最新发布、外部固定摘要、到期和实际配置。该管理员及由其委托的主体不得处理本策略下的记录。修改配置需要新 policy_id 和重新发布。旧进程会拒绝请求。当前时钟策略表只追加，变更时间源和阈值需单独受控迁移。

## 监控授时

独立监控器从至少两个经批准的时间源收集同一采样时刻的 UTC 读数，按各自来源命名。readings 为 JSON 对象，值形如 `2026-12-19T01:00:00.123456Z`。时间差包含向数据库投递的耗时。监控器须如实报告失步及缺失源，不得用数据库时间填补。下列为参数化 SQL 接口。

```sql
INSERT INTO record_clock_samples(tenant_id,readings,synchronized)
VALUES ($1,$2,$3) RETURNING sample,healthy,incident;
-- 独立账号查证原因并复核最新健康采样后执行
INSERT INTO record_clock_reviews(tenant_id,sample,reason) VALUES ($1,$2,$3);
```

启动、失步、上游偏差超限或心跳中断后，暂停客户端流量，检查 record_clock_faults、record_clock_samples 和独立告警。取得晚于最后一次异常拒绝的新健康样本，由其他数据库登录账号复核后再恢复。应用把数据库时钟与服务时钟对照，遇到不可信时间时阻止受控操作，包含在线调阅。回拨期间拒绝记录单独写入 record_clock_faults，不能伪造递增的账本时间。事件中的 clock 保存取样和复核依据。监控器需独立于业务账号，现场验证 NTP 来源、认证、同步质量和采样周期。测试夹具的读数不构成可信授时。

## 入口对账与巡检

record_ingress 在处理请求前写 received，生成响应后写 response。按 X-Tarbox-Ingress 响应头与事件 ingress_id 关联，调查缺失配对和非成功状态。此表及异常时钟表独立于内容哈希链，需另行保护并将进程日志送往独立告警通道。入口证据不可写时拒绝执行业务。若响应状态写入失败，保留未配对的入口记录并报警。核对服务前置代理的请求数，评估连接或数据库中断期间的缺口。

使用 Linux 外部调度器按批准周期运行 `scripts/record-scrub.sh https://网关域名 /受保护路径/reviewer-token`，将域名替换为实际 ASCII 主机名。需要 curl、jq 和仅供巡检的上游 reviewer 服务凭据。巡检请求发往网关，巡检任务不得持有网关到 Tarbox 的密钥。保留标准输出及调度时间。非零退出、未按期运行、存在未决请求都须调查。巡检持有租户锁，耗时较长时可调整 SCRUB_TIMEOUT_SECONDS。另行执行独立归档核验。

## 请求

使用 application/json，每次操作生成新的 request_id。写请求超时后使用完全相同的请求重试。重复请求会返回已提交版本的 ID，且留下新的尝试与重试证据。相同主体及幂等键提交不同动作返回 409。原始字节用标准 Base64 表示，HTTP 默认请求体上限为 2 MiB，包含编码开销。

```json
{
  "request_id": "a814b440-6480-4622-8afb-547c67f6970e",
  "action": {
    "op": "create",
    "path": "/assay/result.txt",
    "data": "NDIK",
    "metadata": {
      "source_id": "instrument-42",
      "observed_at": "2026-12-19T00:00:00Z",
      "media_type": "text/plain",
      "encoding": "UTF-8",
      "context": {"unit": "mg"}
    }
  }
}
```

受控路径是规范化绝对路径标识，可包含目录分隔符。客户端保存响应中的 record_id 和 version_id。parent 是预期的当前版本 UUID，source 和 version 也是版本 UUID。reason 需要非空 code 和 description。context 是字符串映射。

| 角色 | op | action 其他字段 |
|---|---|---|
| writer | create | path、data、metadata。派生记录另传 source 和 metadata.context.program_version |
| writer | correct | parent、data、metadata、reason |
| writer | rename | parent、path、reason |
| writer | delete | parent、reason。释放路径并追加墓碑 |
| writer | restore | parent、source、reason。复制同一记录的非墓碑历史版本，沿用当前路径。可传 snapshot 限定 source 必须属于该快照 |
| writer | snapshot | name。按事件序号封存当前存活版本，返回 snapshot UUID。启用组合挂载时拒绝 |
| 两种角色 | get_snapshot | snapshot。核验并列出封存成员 |
| 两种角色 | lineage | version。查询祖先、后代、快照与回执，不含仅共享祖先的旁支 |
| reviewer | preservation | record。查询 holds、retain_until 和 retained |
| 保全人员 | place_hold | record、case_ref、reason。返回的 event_id 为 hold |
| 保全人员 | request_release | hold、reason。返回的 event_id 为 proposal |
| 保全人员 | release_hold | proposal、reason。由另一人批准 |
| 保全人员 | extend_retention | record、until、reason。until 使用 RFC 3339，仅可延长 |
| 两种角色 | read | version。返回经校验的数据和清单 |
| 两种角色 | history | record 为记录 UUID，按事件顺序列出变更 |
| reviewer | events | after 从 0 开始，每页最多 100 条。后续请求固定首次返回的 through，after 使用上页末尾 seq |
| reviewer | verify | 无。持有租户锁复核链、版本、内容、当前指针、计量与投递项。大数据集运行前评估阻塞时间 |

403 表示权限不足，404 表示版本不可见，409 表示并发或幂等冲突，507 表示历史版本总容量不足。503 时停止依赖返回数据并调查原因。提交结果未知时切勿直接换一个请求 ID 重写。

## 验证边界

- 每次已认证操作先提交 attempt，再在同一业务事务中写版本、成功证据、计量、幂等结果与归档及锚定任务。失败时另记失败事件。核验返回的 unresolved_attempts 可能包含仍在进行的请求，须查证后处理。
- verify 只验证本地一致性。externally_verified 固定为 false。时钟检查须接入受管理的独立监控源。外部回执通过[独立归档工具](record-archive.md)投递和核验。
- 已提供[备份恢复演练](record-archive.md)，尚无物理处置、长期恢复达标证据和普通文件系统全入口强制控制。数据库所有者仍可更改表和触发器。独立入口表记录未经认证和格式错误的响应状态，无法证明客户端收到响应。
- `cargo test --test regulated_records` 需要 DATABASE_URL、建库权限和仅限隔离测试实例的 SET SESSION AUTHORIZATION 权限，以模拟独立时钟复核账号。SQLx 为每个用例创建独立数据库，故障注入仅在用例库中执行。

## 保全与留存

管理角色须在 record_custodians 中独立授权，tenant_id、principal_id、issuer、subject 均须与未委托的个人 reviewer 匹配。解除时复核提议人的有效访问授权、保全授权和策略。多项保全独立生效，全部解除且留存期已过才允许追加墓碑，否则返回 423。更正和改名保留历史版本。到期不会删除任何字节。锚定积压超限期间仍允许新增保全、延长留存和调阅，禁止解除。保全范围为本租户中指定记录的所有版本，派生记录需要单独保全。外部副本、归档和密钥须同步执行组织的保全程序。
