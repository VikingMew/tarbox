# 自管 PostgreSQL 部署

开发库仍可单独运行。这里的配置使用 [pgAudit](https://github.com/pgaudit/pgaudit) 记录数据库活动，使用 [pgBackRest](https://pgbackrest.org/user-guide.html) 加密备份和连续归档 WAL，由 cron 或已有调度平台执行周期任务。数据库日志输出到 stderr，接入已有独立采集端。

## Compose 新库

在仓库根目录执行。使用独立项目和卷，仅绑定 127.0.0.1 的 55432 端口。先由秘密管理工具注入 POSTGRES_PASSWORD、独立随机的 PGBACKREST_REPO1_CIPHER_PASS 及连接此端口 tarbox 库的 DATABASE_URL。后者使用迁移管理员。不要把凭据写入镜像、仓库或命令历史。容器管理员可读取环境变量。另行离线保管备份口令。

```bash
dc() { docker compose -f deploy/postgres/compose.yaml "$@"; }
dc up -d --build --wait
dc exec -T -u postgres postgres pgbackrest --stanza=tarbox stanza-create
dc exec -T -u postgres postgres pgbackrest --stanza=tarbox check
tarbox init
dc exec -T -u postgres postgres psql -X -U postgres -d tarbox -f /etc/tarbox/audit.sql
dc exec -T -u postgres postgres pgbackrest --stanza=tarbox --type=full backup
dc exec -T -u postgres postgres pgbackrest --stanza=tarbox info
```

镜像首次初始化先创建扩展，再载入 audit.conf。已有数据目录不会执行初始化脚本。此处两个本机卷仅适合演练，生产使用独立故障域的备份仓库。归档在 stanza 建立前会重试，检查 pg_stat_archiver、WAL 积压和可用空间。部署完成前禁止开放业务流量。

## 已有自管实例

1. 安装与服务器主版本匹配的 pgAudit 和 pgBackRest。以数据库系统用户管理仓库。将 pgbackrest.conf 放入 /etc/pgbackrest/，按实际情况修改数据目录、仓库、端口和套接字。在 /etc/pgbackrest/conf.d/ 下建立仅数据库系统用户可读的配置文件，在 [global] 下配置 repo1-cipher-pass。确保归档进程、备份与恢复命令使用同一配置。
2. 在 shared_preload_libraries 列表中追加 pgaudit。设置 archive_mode=on 和 `archive_command='pgbackrest --stanza=tarbox archive-push %p'`。已有归档链路须先安排切换和恢复演练。用 pg_ctl 重启，执行上文 stanza-create、check 和 tarbox init。
3. 在目标库以管理员执行 `psql -X -d tarbox -f deploy/postgres/audit.sql`，将 audit.conf 复制到数据目录，在 postgresql.conf 末尾加入 `include = 'audit.conf'`，用 pg_ctl reload。检查 SHOW pgaudit.log 和 SHOW pgaudit.role。建立首份全量备份。
4. 使用独立的非超级用户运行应用。禁止授予任何人 tarbox_audited 角色或其管理权。该角色的权限用于选择记录对象。新增敏感表时更新授权。验证 DDL、角色变动及选定表上的 INSERT、UPDATE、DELETE 日志。普通 SELECT 和 TRUNCATE 不在当前对象审计范围。语句和参数记录默认关闭，仍需对 PostgreSQL 错误日志、日志访问和转发链路做泄密测试。数据库审计可以观察回滚尝试，不能证明事务提交，也无法可靠约束超级用户。

## 周期任务

按账号分别合并 postgres.crontab 和 records.crontab 到现有用户 crontab，避免覆盖其他任务。前者供原生部署使用。Compose 部署在受信管理端调度，命令前加 `docker compose -f /绝对路径/deploy/postgres/compose.yaml exec -T -u postgres postgres`，通过受保护环境提供 Compose 变量。不要为业务进程挂载 Docker 套接字。

后者要求安装 tarbox、flock、curl、jq 和可执行的 scripts/record-scrub.sh，预建私有锁目录和[独立归档卷](../../docs/record-archive.md)。anchor.env 仅限任务账号读取，内容为导出 DATABASE_URL 与 TENANT_ID 的 shell 语句。scrub.env 设置 GATEWAY_ORIGIN 指向[可信网关](../../docs/records.md#上游身份接入)，reviewer.token 仅包含上游巡检凭据。禁止在巡检任务中使用 TARBOX_RECORD_GATEWAY_TOKEN。按租户区分锁、目录和凭据。将作业输出和退出状态送至现有监控端，独立留存最新成功回执。对漏跑、锁冲突、备份超期、归档积压、日志采集中断和巡检失败告警。按现场时区、容量及最大投递延迟调整频次。
