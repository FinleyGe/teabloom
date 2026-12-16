# 快速开始

Teabloom 原生支持 **macOS（Apple Silicon arm64，macOS 13.0+）** 与 **Linux（x86_64）**，同时交付 GPU 加速桌面端（`teabloom`）与独立 MCP 服务端（`teabloom-mcp`）。

## 下载与安装

预构建发布包托管在 [GitHub Releases](https://github.com/FinleyGe/teabloom/releases)，同时提供 **Stable（`v*.*.*`）** 与滚动 **Nightly** 双频道及 `SHA256SUMS.txt` 校验文件。

### macOS（Apple Silicon `arm64`，macOS 13.0+）

1. 在 GitHub Releases 下载 `teabloom-*-macos-arm64.zip`。
2. 解压后将 `Teabloom.app` 拖入 `/Applications`。
3. `Teabloom.app` 内部同时打包了桌面客户端与 `teabloom-mcp` 可执行文件。

::: tip macOS 应用内自动更新
Teabloom 启动后会自动静默检查更新（24 小时节流）。你也可以在 **设置 → 通用（Settings → General）** 中切换 **Stable / Nightly** 频道并执行原子原地替换更新，或通过菜单栏 **Teabloom → 检查更新…** 手动触发。
:::

### Linux（`x86_64`）

1. 在 GitHub Releases 下载 `teabloom-*-linux-x86_64.tar.gz`。
2. 解压并运行内置的用户态安装脚本：

```bash
tar -xzf teabloom-*-linux-x86_64.tar.gz
cd teabloom-*-linux-x86_64
./install.sh
```

脚本会将 `teabloom`、`teabloom-mcp`、应用图标与 `.desktop` 启动项安装至当前用户目录。在 Linux 上，**设置 → 通用** 会检测新版本并提供直达 GitHub Releases 的下载入口。

## 零配置体验 Demo 模式

未配置 PostgreSQL 时直接启动 `teabloom`，应用会立即进入本地内存 **Demo 模式**。QuickJS 公式、Kanban / Gantt 视图、CSV / JSON 导入导出与 Dock 小组件均可完整体验，并内置 4 张示例表：

- **Suppliers（供应商）**：平铺主数据表，供库存表跨表引用。
- **Todo Tasks（任务树）**：3 级任务层级表，内置 `progress_pct` QuickJS 进度汇总公式。
- **Warehouse Inventory（仓储库存）**：4 级 `仓库 → 库区 → 货架 → SKU` 树表，演示 `−/+` 原子步进器、`supplier_id` 跨表引用及 `total_value` / `stock_alert` 公式。
- **Stress Bench（10,000 行压测）**：4 级万行树表，用于体验虚拟滚动与保留祖先路径的实时检索。

## 连接 PostgreSQL

需要持久化存储，或在多个桌面窗口与 AI Agent 之间实时同步数据时，可通过以下任一方式连接 PostgreSQL 15+：

1. **应用内设置（推荐）**：在侧边栏打开 **数据库连接（Database Connection）**（或进入 **设置 → 连接**），填写连接串并测试保存。Teabloom 会以 `0600` 权限将其写入 `~/.config/teabloom/config.toml`。
2. **配置文件**：手动创建 `~/.config/teabloom/config.toml`：

```toml
database_url = "postgres://<user>:<password>@<host>:5432/teabloom"
```

3. **环境变量**：

```bash
export DATABASE_URL="postgres://<user>:<password>@<host>:5432/teabloom"
teabloom
```

首次连接时，Teabloom 会自动执行内置 SQL 迁移；若目标库为空，会自动初始化示例表 `suppliers`、`todos` 与 `inventory`。

::: info 离线 SWR 本地磁盘缓存
Teabloom 维护凭证安全的本地磁盘缓存（Linux 位于 `~/.cache/teabloom`，macOS 位于 `~/Library/Caches/teabloom`，采用 SHA-256 命名空间哈希与 `0700`/`0600` 权限）。冷启动可瞬时回显数据，数据库短暂不可达时自动降级为离线只读浏览。
:::

## 从源码构建

需要 Rust（2024 edition）及对应平台的 GPUI 系统编译依赖。

```bash
git clone https://github.com/FinleyGe/teabloom.git
cd teabloom

# 开发模式运行桌面端
cargo run -p teabloom-app

# 构建 Release 二进制（teabloom 与 teabloom-mcp）
cargo build --release --workspace
```

编译产物位于 `target/release/teabloom` 与 `target/release/teabloom-mcp`。
