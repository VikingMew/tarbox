# 受控记录归档与恢复

[部署指南](../deploy/postgres/README.md)覆盖 pgAudit、pgBackRest 和 cron。pgAudit 保存数据库操作线索，pgBackRest 保护物理集群，Tarbox 负责记录版本与业务事件之间的核对。备份过期策略不能用于清理受保全的证据。

## 单次归档与离线核验

为每个租户预建独立的归档和见证目录。使用支持同步写入、硬链接及无覆盖发布的文件系统。部署方负责限制改写和删除、配置 WORM 留存与法律保全。业务进程无权写入这两个目录。归档进程使用单独数据库账号，按租户串行执行，每次处理启动时可见的积压后退出。

```bash
scope=(--tenant-id "$TENANT_ID" --store /mnt/archive --witness /mnt/witness)
tarbox anchor "${scope[@]}" --batch-size 128
# 独立管理端留存非空批次的 tenant_id、through 和 receipt_hash，核对前序和进度
# 核验时从该管理端取得最新 RECEIPT，不从待核验的目录或数据库中提取
trusted=("${scope[@]}" --pinned-receipt "$RECEIPT")
tarbox verify-archive "${trusted[@]}"
tarbox export-archive "${trusted[@]}" --output /private/new-export --pdf
```

回执 v2 绑定租户、连续序号、链头、Merkle 根、归档内容与前一回执摘要。anchor 可额外传入已保存的前序摘要检查历史连续性。归档文件已写而回执未完成时，恢复挂载并重试相同任务。出现内容不一致或见证回退时停止写入并隔离调查，禁止清空目录重建。核验仅覆盖 verified_through，检查 unwitnessed_batch 和业务端积压。导出目录必须尚不存在，PDF 选项要求 WeasyPrint。用独立渠道保存导出清单摘要。

没有电子签名或第三方时间戳。摘要本身无法证明身份、绝对时间或最新性。若攻击者能同时替换证据与独立摘要，验证可能通过。旧版 v1 回执不能直接混入 v2。升级前冻结旧环境并用旧工具核验和保存旧包、证据、摘要与可复现的验证环境。已有 v1 见证的租户须先完成独立迁移评审，禁止直接切换或删除回执。迁移 20261219000011 对有历史数据的库保留只读旧密钥登记和撤销记录，旧策略证明保存在 legacy_proof。新服务不验证历史签名。

## 加密备份与隔离恢复

常规全量、增量和 WAL 归档可在线运行。需要与独立检查点严格对账时，在以下步骤中冻结所有有关租户的入口、后台任务、策略、角色和时钟写入。保留正在调查的未决尝试，先排空请求并完成最后一次 anchor，更新上述 trusted 参数。

```bash
tarbox recovery-checkpoint "${trusted[@]}"
pgbackrest --stanza=tarbox --type=incr backup
pgbackrest --stanza=tarbox info
psql -X -v ON_ERROR_STOP=1 -d tarbox -c "SELECT pg_create_restore_point('tarbox_verified_001')"
pgbackrest --stanza=tarbox check
```

先有成功的全量备份。每次使用唯一恢复点名，在独立管理域保存各租户 checkpoint、最新回执、备份标签、恢复点、时间线和配置版本。确认 WAL 已归档再恢复写入。检查点只证明该切点的状态，灾后必须核查切点之后的全部差异。

在隔离主机准备相同主版本、扩展和仓库解密配置，禁用生产网络、任务与归档写入。使用空目录以及目标恢复点之前已结束的备份。核对表空间和外部配置路径，禁止复用生产目录。

```bash
pgbackrest --stanza=tarbox --pg1-path="$RESTORE_DIR" --set="$LABEL" \
  --type=name --target=tarbox_verified_001 --target-action=promote restore
pg_ctl -D "$RESTORE_DIR" -l "$RESTORE_LOG" -o "-p 55433 -c archive_mode=off -c listen_addresses=localhost" -w start
# 确认恢复达到目标、pg_is_in_recovery() 为 false，并将连接指向隔离库
DATABASE_URL="$RESTORED_URL" tarbox verify-recovery "${trusted[@]}" --checkpoint "$CHECKPOINT"
```

逐租户核对控制状态、保全、业务内容、事件和投递回执，另核对角色、权限、配置、外部日志及最新独立证据。任何失败均保持隔离。定期记录恢复时间与数据损失窗口。

## 复现实验

非 root 账号在 PATH 中准备 initdb、pg_ctl、psql、pgBackRest、openssl 和 jq，安装对应主版本 pgAudit。运行 `cargo test --locked --test regulated_records disaster_recovery -- --ignored`。测试创建私有 Unix 套接字集群，检查回滚 SQL 和 DDL 日志、敏感字面量、全量与增量备份、错误口令、指定恢复点及业务一致性，退出后清理。
