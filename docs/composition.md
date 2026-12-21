# Phase 5 文件系统组合

默认构建包含组合功能。升级前备份数据库，设置 DATABASE_URL 指向目标实例，再运行 `tarbox init`。迁移会为旧实验版未初始化的 WorkingLayer 和 COW 挂载创建初始层链，并保留现有工作层。旧的 experimental-composition 特性名保留兼容性，构建无需传入。下例使用两个新租户。普通文件的 FUSE、WASI、REST 和 CLI 共用 FileSystem。独立受控记录服务不开放组合访问。

## 最短验证路径

```bash
tarbox tenant create source
tarbox tenant create agent
cat >source.toml <<'TOML'
[[mounts]]
name = "memory"
path = "/memory"
source = "working_layer"
mode = "rw"
TOML
tarbox mount validate -c source.toml
tarbox mount apply --tenant source -c source.toml
tarbox --tenant source touch /memory/notes
tarbox --tenant source write /memory/notes first
tarbox snapshot --tenant source -m memory --name v1
tarbox publish --tenant source -m memory --name shared --scope allow_list --allow agent
cat >agent.toml <<'TOML'
[[mounts]]
name = "workspace"
path = "/work"
source = "working_layer"
mode = "rw"

[[mounts]]
name = "knowledge"
path = "/knowledge"
source = "published:shared"
mode = "ro"

[[mounts]]
name = "private"
path = "/private"
source = "published:shared"
mode = "cow"

[[mounts]]
name = "instructions"
path = "/instructions.txt"
source = "working_layer"
mode = "rw"
file = true
TOML
tarbox mount apply --tenant agent -c agent.toml
tarbox --tenant agent write /private/notes local
tarbox --tenant source write /memory/notes second
tarbox --tenant agent cat /knowledge/notes  # second
tarbox --tenant agent cat /private/notes    # local
tarbox mount resolve --tenant agent /knowledge/notes
tarbox mount list --tenant agent --json
tarbox mount export --tenant agent -o saved.toml
tarbox snapshot --tenant agent --all --name s1 --skip-unchanged
tarbox mount layers --tenant agent -m private
tarbox mount restore --tenant agent -m private --layer s1
```

FUSE 仍使用 `tarbox --tenant agent mount /mnt/agent`。先建立空的本地挂载目录。组合文件以直接 I/O 打开，避免页缓存绕过撤销检查。目录项和属性仍有短期内核缓存。

## 配置与数据生命周期

- name 是租户内唯一引用名，省略时取路径末段。path 必须为规范绝对路径，禁止重叠、嵌套、点段和保留的 /.tarbox。单文件挂载设置 file=true。中间虚拟目录只读。所有挂载都停用时根目录为空。
- 只要配置仍有条目，未匹配的路径不可访问。首个挂载遮住原有租户树，最后一个条目被移除后原树重新可见。此操作不会自动搬迁原树数据。
- **apply、PUT 和 import 会替换整份配置。** 同名同源挂载保留层链和发布，修改来源或文件类型要求显式移除旧项。遗漏或删除挂载会级联删除其局部历史、私有数据及发布。操作前导出数据或备份。export 只保存配置。暂时停用应使用 disable 或 enabled=false。
- WorkingLayer 允许 ro 和 rw。单独的 Layer 和 Published 允许 ro 和 cow。Host 允许三种模式。写入 cow 时仅更新本租户，删除使用白化记录。跨挂载复制按目标权限创建新文件，重命名返回 EXDEV，只读写入返回 EROFS。挂载点本身不能通过文件操作删除或移动。
- `layer:<源挂载 UUID>:current` 跟随同租户工作层。也可指定快照 UUID 或名称。使用 `layer:<租户名或 UUID>:<层名或 UUID>` 时，必须能唯一识别来源。跨租户要求命中当前获授权的发布，并转换为发布引用。建议使用明确的 `published:<发布名>`。subpath 相对来源根，可用于挂载单个文件。
- 单次 snapshot 的 -m 可重复。批量按挂载 ID 排序加锁，任一失败全部回滚。--skip-unchanged 按本地工作层是否存在变更记录判断，外部源独自变化时需省略该选项。--all 选择有工作层的已启用挂载。快照把当前工作层封存并派生新层。restore 从指定快照分叉，保留恢复前的工作层。COW 快照会额外保存下层内容，读取仍须具备来源权限。Host 快照前须暂停外部写入，跨主机文件系统与 PostgreSQL 不具备共同事务。
- 租户配额约束当前工作层中的本地文件数据。Host 直写受宿主机配额约束。历史和下层副本占用需单独监控。挂载层当前按变更路径存储整文件字节，未变文件沿父链读取。大文件和深层链需按实际负载评测。
- 只有启用的 WorkingLayer 可发布。每个挂载最多一个全局唯一发布名。切换固定版本前先取消现有发布。已绑定的读取者每次访问重新检查权限。发布名称重新使用会指向新发布，生产中应避免复用。跨租户审计 metadata.mount 包含发布名、来源租户和层 ID，权限拒绝不会暴露受限来源信息。

## 宿主机边界

默认禁止 Host。只从受信任的服务进程设置 TARBOX_HOST_CONFIG，指向运维人员控制、租户不可写的文件。修改后重启相关进程。示例配置如下。

```toml
[security.host_mounts]
allowed_paths = ["/srv/tarbox/shared"]
denied_paths = ["/srv/tarbox/shared/private"]
```

也可用 TARBOX_HOST_ALLOWED_PATHS 和 TARBOX_HOST_DENIED_PATHS，以 Linux 路径列表分隔符分隔。指定策略文件时优先读取文件，解析失败拒绝访问。只挂载专用目录或普通文件，逐级拒绝符号链接和多链接文件。禁止将数据库目录、密钥、配置和设备目录加入授权范围。路径权限由服务进程实际系统用户决定。单租户 REST 令牌可管理挂载和发布，允许使用 Host 时应按租户隔离进程、目录和操作系统权限。只读共享使用只读系统挂载。

## 命令速查

```bash
tarbox mount list --tenant agent --toml
tarbox mount disable --tenant agent -m knowledge
tarbox mount enable --tenant agent -m knowledge
tarbox mount update --tenant agent -m workspace --mode ro --enabled true
tarbox publish list --tenant source --json
tarbox layer list-published --tenant agent --scope all
tarbox layer publish-info shared --tenant agent
tarbox layer publish-update shared --tenant source --description "Team notes"
tarbox layer publish-revoke shared --tenant source agent
tarbox layer publish-allow shared --tenant source agent
tarbox unpublish --tenant source -m memory
tarbox publish --tenant source -m memory --layer v1 --name fixed --scope public
```

也支持 layer publish 和 layer unpublish --layer UUID。mount remove -m NAME 删除单项，mount clear 清空租户配置。两个命令都要求 --tenant。管理操作需要指定所属租户。无租户的发现命令仅显示公开发布。

## HTTP

使用[文件服务](rest.md)的 Bearer 令牌。下表中 T 表示 /tenants/{tenant_uuid}。所有路径上的租户必须与服务启动时绑定的租户相同。完整请求参数见 GET /openapi.json。

| 方法 | 路径 | 请求或作用 |
|---|---|---|
| GET / PUT / POST | T/mounts | 列出、整份替换、增加单项 |
| POST / GET | T/mounts/import、T/mounts/export | 简化 JSON 配置导入、导出 |
| PUT / DELETE | T/mounts/{entry_uuid} | 更新 mode、enabled、metadata 或删除 |
| POST | T/mounts/{entry_uuid}/enable、disable | 动态启停 |
| GET | T/resolve?path=/work/a | 挂载名、相对路径、来源、权限 |
| GET | T/mounts/{name}/layers | 当前工作层和历史 |
| POST | T/mounts/{name}/snapshot | name、可选 description |
| POST | T/snapshot | name、mounts 名称数组、skip_unchanged。空数组选择全部 |
| POST | T/mounts/{name}/restore | layer_id |
| POST / DELETE | T/mounts/{name}/publish | 发布或取消发布 |
| POST / PUT / DELETE | T/layers/{layer_uuid}/publish | 按层发布、更新范围或描述、取消 |
| GET | T/published-mounts | 自有发布 |
| GET | /published-layers | scope 可为 public 或 all，可按 owner_tenant_id 过滤 |
| GET | /published-layers/{name} | 有权查看的发布详情 |

完整配置以 mounts 数组包装，单项支持 virtual_path、source_type、host_path、source_mount_id、source_layer_id、source_tenant_id、published_layer_name、source_subpath、mode、enabled、is_file、metadata。简化格式与 TOML 字段一致。发布 target 取 working_layer 或 layer，后者要求 layer_id。scope 取 public 或 allow_list，allowed_tenants 使用 UUID 数组。

```json
{"mounts":[{"name":"work","path":"/work","source":"working_layer","mode":"rw"}]}
```

```json
{"publish_name":"team-data","target":"working_layer","scope":"allow_list","allowed_tenants":[]}
```

配置冲突和重复发布返回 409，拒绝访问返回 403，缺少对象返回 404，模式或来源无效返回 400，JSON 类型错误由 Axum 返回 422。使用挂载快照接口管理组合历史，原租户级 checkpoint 和 CSI 快照不包含组合树。

## 验证

在独立 PostgreSQL 测试库执行以下命令。最后一项需要 Linux FUSE 权限。

```bash
cargo test --locked --lib
cargo test --locked --test composition_e2e --test mount_io --test composition_http --test composition_cli -- --test-threads=4
cargo test --locked --test fuse_mount_e2e_test test_fuse_composed_tenant -- --ignored
```

### Phase 5 验收记录

2026-12-19 在 Linux、PostgreSQL 18 上执行。默认构建通过 701 项，全特性通过 702 项。另以单线程执行 14 项环境测试，全部通过，包括真实 FUSE 组合挂载。两种构建的测试有重叠。本文前两段 Bash 示例在空库完成了创建、配置、读写、快照、恢复、授权与撤销。

| 范围 | 验证位置 | 核心断言 |
| --- | --- | --- |
| Task 19 挂载 | tests/mount_io.rs、tests/composition_cli.rs | 旧数据升级、路径冲突、单文件元数据、Host 目录边界 |
| Task 20 发布 | tests/composition_e2e.rs、HTTP 与 CLI 测试 | 固定版本、跟随工作层、租户隔离、动态撤权 |
| Task 21 层链 | tests/mount_io.rs 共 24 项 | 并发写与快照、配额和批量回滚、目录删除、恢复、WASI |
| Task 22 HTTP | tests/composition_http.rs 共 35 项 | 路由、错误码、导入导出、租户绑定、OpenAPI |
| Task 23 CLI | tests/composition_cli.rs 共 26 项 | 真实进程、TOML、表格与 JSON、配置及发布生命周期 |

用 LLVM 源码覆盖率统计默认构建的库、二进制与上述四组集成测试，另含 layer_integration_test、filesystem_layer_integration_test、rest_audit 和 csi_wasi_e2e，共 528 项。统计范围为 src/composition、src/cli、组合 HTTP 路由和处理器、API 错误映射、挂载与发布仓储及其模型、storage/layer.rs。共 21 个含可执行行的文件，覆盖 2772 / 2917 行（95.03%），单文件最低 84.14%。此数值仅代表上述范围。
