# 官方 Agent Skills

Teabloom 仓库的 `skills/` 目录内置了 **5 个官方便携 Agent Skills**（遵循通用 `SKILL.md` 规范），帮助 Claude Code、Hermes Agent、Cursor 等 AI 助手安全、准确且节省 Token 地驾驭全部 22 个 MCP 工具。

## 内置 Skills 一览

| Skill 名称 | 核心场景 |
| --- | --- |
| `teabloom-schema-modeling` | 根据自然语言需求设计与演进表结构，合理选择 `tree_enabled` 树形或平铺布局、配置强类型列（外键 `reference`、单选/多选、原子步进器）与已保存视图。 |
| `teabloom-formula-authoring` | 编写、Dry-Run 校验与调试 QuickJS 沙箱公式列，熟练使用 `row`、`children`、`parent`、`ref()` 与 `descendants`（`_depth` / `_is_leaf`），排查 `#ERR` / `#CYCLE` / `#REF` / `#TIMEOUT`。 |
| `teabloom-data-migration` | 将 CSV、TSV、Markdown 表格、JSON 导出或电子表格数据迁移入库，涵盖类型推断、选项对齐、层级还原与 `batch_write_rows` 单事务批量写入（每批 1–200 条）。 |
| `teabloom-todo-tree-capture` | 将会议纪要、头脑风暴或发布清单整理为清晰的 2–3 级父子任务树，通过 `client_ref` / `parent_ref` 在单次 `batch_write_rows` 事务中原子落库。 |
| `teabloom-ops-digest` | 生成每日/每周站会摘要、逾期任务扫描、低库存预警与近期变更审计报告，结合 `columns` 投影、`omit_nulls: true`、结构化 `filters` 与 `list_row_history` 极致压缩 Token。 |

## 一键安装（`install-skills.sh`）

在克隆的 Teabloom 仓库根目录执行 `./scripts/install-skills.sh`，即可将全部 5 个官方 Skills 以软链接（或复制）方式安装到对应 Agent 目录：

```bash
# 默认：软链接安装至 ~/.claude/skills（Claude Code / Delta）
./scripts/install-skills.sh

# 软链接安装至 ~/.agents/skills（通用 Agent 目录）
./scripts/install-skills.sh --agents

# 同时安装至 ~/.claude/skills 与 ~/.agents/skills
./scripts/install-skills.sh --all

# 安装至自定义目录（例如 Hermes Agent）
./scripts/install-skills.sh --dir ~/.hermes/skills

# 复制文件而非创建软链接
./scripts/install-skills.sh --all --copy
```

::: tip 安全幂等重跑
重复运行脚本会自动刷新已有的软链接；如果目标路径已存在非软链接目录，脚本默认跳过保护，传入 `--copy` 时才会覆盖更新。
:::
