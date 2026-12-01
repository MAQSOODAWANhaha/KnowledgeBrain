<!-- reviewed-through: c74bd51 (2026-11-26) -->
# 活错题本（Lessons）

开工改代码前必读。本页只保留**近期反复出现、跨模块高价值**的防错规则。活跃规则用一级编号列表，文档守卫检查 10 条和全文 150 行的上限。
每条包含：**规则 / 原因 / 证据（commit 或 BUG）/ Seen 计数（按不同日期或里程碑计）**。

- **晋升**：同一规则在 **3 个不同日期或里程碑**出现（`Seen 3×`），晋升进 [工程与验收标准](docs/code-standards.md) 或下沉为自动化 Guard Test，并从本页移出。
- **不替代**：单次事故详情记 [问题记录](docs/tender/bug-fix.md)；动态运行状态记 [交接](docs/tender/README.md#当前状态交接)。

## 活跃规则

1. **Prompt 允许的输出形态与宿主校验器必须共用单一真源或有双向断言测试。**
   - 原因：提示允许某种输出形态或省略默认空字段，宿主校验却按旧口径拒收，会导致合法回包整包失败或覆盖重复记账。
   - 证据：历史招标分析与编制多轮回包拒收回归（见 `docs/tender/bug-fix.md`）。
   - Seen 2×（2026-11-18，2026-11-23）。

2. **内部/编译态定位字段不得越过公开投影边界。**
   - 原因：内部排序或定位元数据直出到下游合同或身份摘要，会触发严格 Schema 拒收或缓存误失效。
   - 证据：冻结来源与大纲编译路径的公开投影边界回归（见 `docs/tender/bug-fix.md`）。
   - Seen 2×（2026-11-18，2026-11-23）。

3. **读失败、解析失败、映射缺失或回包不完整只能表示“未知”，绝不降级成空列表或 0 项。**
   - 原因：静默当成“无记录/无要求”会掩盖真实缺口、放行错误确认或丢失待核问题。
   - 证据：`BUG-005`（不完整 JSON 禁止修补强纳）及后续跨包漏报回归。
   - Seen 2×（2026-10-17，2026-11-23）。

4. **修一处缺陷前，全仓 `rg` 同类兄弟调用点与跨层口径，一次修齐。**
   - 原因：只修报错的单个分支会留下其余路径在下一轮继续复发。
   - 证据：分析核验与覆盖归属多处各自比较或过滤导致二次修复。
   - Seen 2×（2026-11-18，2026-11-23）。

5. **文档只写现在时，改代码同提交核对源码路径、环境变量、端口和相邻权威页。**
   - 原因：长期“打补丁不删旧句”或改代码不更新说明，会让后续 Agent 按错误端口、已删模块或相互矛盾的交互规范写代码。
   - 证据：2026-11-23 全仓审查发现多处文档引用已删路径、错误环境变量名与过期 CI 状态。
   - Seen 2×（2026-11-18，2026-11-23）。

6. **独立 worktree 作业，提交后立即 `git show --stat HEAD` 核对文件边界。**
   - 原因：多会话共用同一 checkout 会互相覆盖未提交修改、混入无关文件或把他人提交挤掉。
   - 证据：多分支并行开发期间通过独立 worktree 隔离避免工作区冲突。
   - Seen 1×（2026-11-23）。

7. **修改 `services/docreader/parser/*.py`（哪怕只改注释）会改变 `parser_version()` 原始字节哈希，必须同步刷新跨语言 fixture 并跑回归。**
   - 原因：`source_contract.py` 对 9 个解析文件的原始字节做 SHA-256；只改注释不跑 `generate_excel_wire_fixture.py` 与 `pytest tests/test_excel_wire_fixture.py` 会直接打红 CI。
   - 证据：`84d1fe4` 更新 `pdf_parser.py` 注释导致 `crates/docparser/tests/fixtures/python-excel-wire.pb` 指纹失配。
   - Seen 2×（2026-11-24，2026-11-26：`40d80ae` 再次漏刷 `python-excel-wire.pb`，见 BUG-343）。

8. **测试严禁硬编码本机路径或依赖模块 import 期的本机默认端口，且合入 `main` 前必须跑齐对应栈的 L0/L1 检查。**
   - 原因：本机存在 `testdata/bid/` 和 `127.0.0.1:16379` Redis 会掩盖硬编码路径与 import 期绑定默认端口的 bug，推到干净 CI runner 立即失败；未跑 `cargo fmt/clippy`、`npm ci` 也会直接阻断下游全部 acceptance 与镜像发布 job。
   - 证据：2026-11-24 CI 连续红灯排查（`tender_routes.rs` fmt/clippy、`web/package-lock.json` 缺 `esbuild@0.28.2`、`test_directory_compile.py` 硬编码 `111.pdf`、`test_skeleton.py` Redis import 顺序、CI 缺 `poppler-utils`）。
   - Seen 1×（2026-11-24）。

9. **新增 SQL 迁移必须同步更新隔离工作流测试库初始化并在隔离 PostgreSQL 上实跑 `tests/workflow`。**
   - 原因：`WebBridge.setup()` 等启动探针校验完整表结构；若只加 `migrations/*.sql` 而漏更新 `services/docreader/tests/database.py` 的测试 schema 初始化，依赖 `runtime` 夹具的工作流测试在 CI 会全数因 `UndefinedTable` 失败。
   - 证据：`BUG-343`（`eb9ec86`，新增 `tender_authoring_gap_dispositions` 后 `python` job 全红）。
   - Seen 1×（2026-11-26）。

10. **兼容网关下的结构化输出不可省略系统提示词 Schema，且互斥字段约束须在 Schema 与 Prompt 双端写透。**
    - 原因：部分 OpenAI 兼容网关会忽略或降级 `response_format.json_schema`；若任务跳过 `schema_prompt()` 内嵌Schema，模型就看不到字段枚举与互斥约定，触发大量无效 `kind` 丢项与合同违例。
    - 证据：`BUG-342`（`97a88a1`，统一 v2 `extract` 走 `json_object` + 系统提示词内嵌同源 Schema）。
    - Seen 1×（2026-11-26）。
