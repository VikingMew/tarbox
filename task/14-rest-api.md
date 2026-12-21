# Task 14: REST API

## 状态

**✅ 已完成**。已交付范围见[接口及审计说明](../docs/rest.md)。

## 目标

实现完整的 REST API 服务，基于 Axum 框架提供 HTTP 接口，供 WASI 模块、外部客户端和 Web Dashboard 访问。

**核心功能**：
- 文件系统操作 API
- 租户管理 API
- Layer 管理 API
- 审计查询 API
- 文本文件差异 API
- 系统管理 API

## 优先级

**P2 - 云原生集成**

## 依赖

- Task 05: FUSE 接口 ✅ (FilesystemInterface)
- Task 06: 数据库层高级 ✅
- Task 08: 分层文件系统 ✅

## 依赖的Spec

- **spec/06-api-design.md** - API 设计规范（核心）
- spec/14-filesystem-interface.md - 文件系统接口

## 实现内容

### 1. API 服务器框架 (`src/api/`)

- [x] REST 服务器 (Axum)
- [x] 路由定义
- [x] Bearer 认证与请求日志，默认不开放跨域
- [x] 错误处理
- [x] 请求/响应模型

### 租户管理

- [x] 独立 serve-admin 服务。GET /tenants、GET /tenants/{id}、POST /tenants、DELETE /tenants/{id}

### 2. 文件系统 API

- [x] GET /fs/stat
- [x] GET /fs/list
- [x] GET /fs/read
- [x] POST /fs/write
- [x] POST /fs/mkdir
- [x] DELETE /fs/remove
- [x] POST /fs/rename
- [x] POST /fs/copy

### 3. Layer 管理 API

- [x] GET /layers
- [x] GET /layers/{id}
- [x] POST /layers/checkpoint
- [x] POST /layers/switch
- [x] GET /layers/current
- [x] GET /layers/{id}/changes
- [x] POST /layers/squash
- [x] DELETE /layers/{id}

### 4. 审计 API

- [x] GET /audit/query
- [x] GET /audit/stats
- [x] GET /audit/user-activity

### 5. 文本文件 API

- [x] GET /files/diff
- [x] GET /files/history
- [x] GET /files/content

### 6. 系统管理 API

- [x] GET /system/status
- [x] GET /system/metrics
- [x] POST /system/cache/flush
- [x] GET /health

## 验收标准

- [x] 本任务所列端点实现
- [x] 单租户凭据和独立管理凭据隔离
- [x] 错误处理完整
- [x] OpenAPI 请求文档生成
- [x] 集成测试覆盖率 >80%

## 验收记录

针对 src/api.rs 与 src/api/ 的集成测试行覆盖率为 95.30%（974 / 1022）。运行 [scripts/audit-coverage.sh](../scripts/audit-coverage.sh) 复核。测试覆盖两个服务、组合路由、身份边界、流式订阅、事务失败、错误码及 JSON 错误结构。新增 GET /audit/analysis 和 GET /audit/metrics。普通服务与受控服务的路由和授权分离。

## 预计工作量

2-3 周

## 参考资料

- spec/06-api-design.md
- Axum 文档
