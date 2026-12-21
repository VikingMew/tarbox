# Development Scripts

This directory contains scripts to help with development workflow.

## install-hooks.sh

Installs Git hooks for the Tarbox project.

### What it does

The script installs a pre-commit hook that automatically runs:
1. `cargo fmt --all -- --check` - Ensures code is properly formatted
2. `cargo clippy --all-targets --all-features -- -D warnings` - Checks for linting issues

### Usage

After cloning the repository, run:

```bash
./scripts/install-hooks.sh
```

### Bypassing hooks

If you need to bypass the pre-commit checks (not recommended):

```bash
git commit --no-verify
```

### Why use hooks?

- **Consistency**: Ensures all commits follow the project's code style
- **Early detection**: Catches formatting and linting issues before CI
- **Saves time**: Prevents failed CI builds due to formatting/linting issues
- **Team alignment**: Everyone follows the same standards automatically

### Hook behavior

When you run `git commit`, the hook will:
- ✅ Allow commit if all checks pass
- ❌ Block commit if formatting issues are found (run `cargo fmt --all` to fix)
- ❌ Block commit if clippy warnings are found (fix the warnings manually)

The hook runs quickly (usually < 5 seconds) and provides clear feedback.

## 受控记录备份

[pgBackRest](../deploy/postgres/README.md) 负责加密备份和 WAL 归档。执行前阅读[停写、独立见证与恢复检查要求](../docs/record-archive.md#加密备份与隔离恢复)。

`record-scrub.sh` 从外部定时调用受控接口，执行[链与版本巡检](../docs/records.md#入口对账与巡检)。

## 审计和 REST 覆盖率

设置 DATABASE_URL 指向专用测试库并安装 llvm-tools-preview 后运行 `scripts/audit-coverage.sh`。脚本分别执行单元与集成测试，检查 [Task 11](../task/11-audit-system.md) 和 [Task 14](../task/14-rest-api.md) 的行覆盖率门槛。
