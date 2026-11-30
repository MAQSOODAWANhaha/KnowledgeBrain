# KnowledgeBrain 部署

默认招标栈：API、Worker、Retention、DocReader、Python招标worker/dispatcher、PostgreSQL、Redis、MinIO。
Neo4j（`knowledge` profile）与 OnlyOffice（`editing` profile）不随招标栈自动启动。
原图复核使用 Chat。Rust OCR 可用独立 VLM，也可复用支持图像的 Chat。将已确认支持图像的模型配置为同端点 OCR 时，可在 `.env` 设置 `KNOWLEDGEBRAIN_CHAT_SUPPORTS_IMAGES=true`，Compose 将其传入 API 和知识 Worker。Python 招标图片处理读取 `KNOWLEDGEBRAIN_VLM_*`。

默认 Compose 项目名为 `kb`，容器统一命名为 `kb_<服务名>`，例如 `kb_api`、`kb_postgres`。
项目的网络和数据卷也使用 `kb` 命名空间。Python 招标工作流随 `runtime` 启用，也可通过
`python-tender` profile 独立启动，复用 PostgreSQL、应用数据库账号和 Redis；不再单独部署
数据库、Redis 或配置另一组连接地址。

## 最少配置

复制 `.env.example` 后，仅明确填写：

- `POSTGRES_USER/PASSWORD`：唯一应用数据库账号，所有应用组件共用；不得使用 `postgres`。
- `KB_ADMIN_USERNAME/PASSWORD`：本地登录管理员（选择 LDAP 时不要求本地引导）。
- `JWT_SECRET`：独立 JWT 密钥，没有固定秘密回退。
- `GRPC_AUTH_TOKEN`：API与DocReader共享的独立认证密钥，Python业务桥接要求显式配置。
- `MINIO_ROOT_USER/PASSWORD`：标准内置对象存储账号；外部 S3 使用自己的访问凭据。
- `KNOWLEDGEBRAIN_CHAT_BASE_URL/API_KEY/MODEL` 和整数 `KNOWLEDGEBRAIN_CHAT_MAX_CONTEXT_TOKENS`。

上下文 `131072` 是用户当前选择，而非永久代码上限。其余预算、超时、并发使用默认；
无需 `KB_TENDER_AGENT_LIMITS` 或 tokenizer calibration JSON。Python 图片处理独立读取 `KNOWLEDGEBRAIN_VLM_BASE_URL/API_KEY/MODEL`，三项均需配置，不自动复用 Chat 配置或按模型名猜测能力。思考档位环境变量 `KNOWLEDGEBRAIN_CHAT_REASONING_EFFORT` 与 `KNOWLEDGEBRAIN_OUTLINE_REASONING_EFFORT` 支持标准值 `none`/`minimal`/`low`/`medium`/`high`/`xhigh`（留空则请求不带 `reasoning_effort`）。大纲生成直接复用 `KNOWLEDGEBRAIN_CHAT_BASE_URL`/`API_KEY`/`MAX_CONTEXT_TOKENS`，仅按需提供 `KNOWLEDGEBRAIN_OUTLINE_MODEL` 与 `KNOWLEDGEBRAIN_OUTLINE_REASONING_EFFORT` 覆盖模型名或思考档位（全空时沿用 Chat）。
招标模式 `KNOWLEDGEBRAIN_KNOWLEDGE_ENABLED=false`，不以空 Embedding 地址伪装就绪。

配置优先级为进程环境、显式 env 文件、程序默认。Compose `.env` 仅提供插值，支持的覆盖
在 Compose environment 中逐项声明。密码保留原字节，含 `$` 或 `#` 的值在 env 文件使用单引号。
不要将实际密码、密钥、带凭据 URI、渲染后的 Compose 配置贴入日志或提交仓库。

Compose 统一传递 `KNOWLEDGEBRAIN_CHAT_*`、`KNOWLEDGEBRAIN_VLM_*` 和
`KNOWLEDGEBRAIN_EMBEDDING_*`，不再向容器重复传递 `LLM_*`/`EMBEDDING_*` 别名。
API 接收登录、LDAP 和 OnlyOffice 配置；Rust/Python worker 共享模型配置；Retention、
Python 初始化和 dispatcher 仅接收各自需要的存储、队列或数据库配置。
已移除没有消费者的 `KNOWLEDGEBRAIN_SHARED_CONCURRENCY`，其余仍在使用的并发配置保留。

### 数据库与网络

标准初始化 wrapper 仅在新卷初始化数据库：引擎管理员 `postgres` 无密码且只允许容器本地
Unix socket 管理，TCP 使用 SCRAM；用户提供的应用账号无 superuser/建库/建角色权限，拥有应用
schema，所有应用进程共享此账号。`migrate` 统一初始化业务表，API/Worker
不执行 DDL。共享账号意味着不再有运行角色级权限隔离；业务授权、租约和引用保护仍保留。
只支持全新数据库，不提供旧库兼容或升级；不接管、清库或重置旧账号。数据库不承担用户资源授权，不检查应用账号的固定权限布局。

Rust 从 `POSTGRES_HOST/PORT/DB/USER/PASSWORD` 安全组装一个连接；无需用户 URL 编码密码。
完整 `DATABASE_URL` 属于外部/宿主高级覆盖，若同时设置 split 字段必须一致，否则拒绝。
标准 Compose 本身包含默认内部 split 拓扑，因此外部覆盖应同步这些字段，或使用专用 overlay
移除它们和内置数据库依赖。外部服务应由其管理员预建扩展及应用账号，不能自动夺取管理权限。

默认仅发布浏览器/API，数据库、Redis、MinIO 和 DocReader 不映射宿主端口。
容器连接使用服务名；宿主开发必须用明确的 loopback 端口映射 overlay 和对应连接参数，
不可把 `postgres`、`redis` 等 Compose DNS 直接交给宿主进程。
S3 仅在默认内部 `http://minio:9000` 且未提供访问凭据时派生 MinIO 账号；外部地址要求独立凭据。
跨主机 DocReader 的 TLS/证书策略需显式部署 overlay，禁止缺证书时降级；标准私有单机网络
要求显式配置 `GRPC_AUTH_TOKEN`，同值注入客户端与服务端。

Python 使用同一组 `.env` 的 `POSTGRES_*` 值，由 Compose 映射为 libpq 标准
`PGHOST/PGPORT/PGDATABASE/PGUSER/PGPASSWORD`，避免在 Compose 中拼接带密码的 URL；
显式 `DATABASE_URL` 也可复用。Redis 使用相同 `REDIS_URL`，Dramatiq 的
`python-tender` namespace 与 Rust 的 `kb:` 前缀区分。业务表由共享migrator初始化，
Python init只读核验业务表并初始化LangGraph checkpoint；DocReader与三个Python角色共享
`python-tender-artifacts` 卷。

网页正文编制可选择知识资产的固定版本；后台回读地址由
`KNOWLEDGEBRAIN_INTERNAL_API_URL` 指定，Compose默认为容器内 `http://api:8080`。
宿主运行Python时须显式使用宿主可达的API地址。回读凭据由共享`GRPC_AUTH_TOKEN`
临时签发，任务只保存产品/版本ID；未选择资料版本时不依赖此地址或知识库配置。

## 招投标编辑接入状态

ONLYOFFICE 不是招标分析和大纲生成的前置条件。需要编辑时显式启用
`editing` profile，提供其 JWT/能力密钥及浏览器/API origin；没有固定秘密回退。
编辑、保存和验收要求见 [ONLYOFFICE](../docs/tender/workbench.md)。

## 数据库初始化与升级

Python运行及Word版本映射统一在初始迁移 `20261028000003_tender.sql`，后续结构变化新增时间戳SQL。
本次重建从全新数据库开始，不兼容此前未登记迁移的历史结构；采用新迁移链后支持正常增量升级。
修改迁移文件不授权对运行库执行迁移、清库或部署。

`migrate` job 使用 SQLx按时间戳顺序执行 `migrations/`：初始三个版本依次建立平台、知识库和招标表，
后续仅应用未执行版本。`_sqlx_migrations`保留版本和校验和；已执行文件不可改写。
每份SQL独立事务，失败后从未完成版本重试。数据库不创建自定义业务函数或触发器。
业务表由migrator统一拥有建表入口，API、Worker、Retention和Python请求不执行业务DDL或在线修复。

```bash
cp deploy/.env.example deploy/.env
# Fill required values; use fresh isolated data only.
./deploy/deploy.sh create
```

单独启动 Python 工作流（`runtime`已包含它；复用同一项目内的 PostgreSQL/Redis）：

```bash
docker compose --env-file deploy/.env \
  -f deploy/docker-compose.yml -f deploy/docker-compose.local.yml \
  --profile python-tender up -d --build python-tender-worker python-tender-dispatcher
```

先由 `migrate` 完成共享数据库baseline，再由 `python-tender-init` 核验业务表并创建
checkpoint，最后启动worker/dispatcher。
两角色的健康检查实际执行 `docreader.jobs.healthcheck worker|dispatcher`，只读检查本容器
角色进程、数据库必要表/列及Redis；探针总时限8秒，Compose健康检查时限10秒。
探针核对统一业务表及checkpoint；缺表/缺列即失败，不由首次页面请求补建业务表。
三者没有新增宿主端口。该 profile 不自动切换 Rust 链路，也不会自行提交文件或调用模型。
原件提交、状态核对和人工确认见[工作流运行手册](../docs/tender/runbook.md)。

生产发布使用 `deploy/release-descriptor-v1.json`：

`knowledgebrain-release` 将八个应用服务映射到五份镜像：Python init/worker/dispatcher
复用descriptor中的DocReader镜像，不扩大镜像协议。启动保持 `--no-deps`，依次确认
数据依赖、migrator退出0、Python初始化退出0、DocReader及两Python角色健康，最后启动
API、Rust worker及retention；Python角色command严格校验，不注入Rust的BIN参数。
合同及隔离探针验证不代表正式发布验收。

```json
{
  "schema_version": 1,
  "release_revision": "...",
  "git_sha": "40-lowercase-hex",
  "images": {
    "migrator": "registry/name@sha256:<64hex>",
    "api": "registry/name@sha256:<64hex>",
    "worker": "registry/name@sha256:<64hex>",
    "retention": "registry/name@sha256:<64hex>",
    "docreader": "registry/name@sha256:<64hex>"
  }
}
```

字段 exact、`additionalProperties=false`，images key set 固定，JSON 键顺序由 JCS 规范化。`release_revision` 使用 exact ASCII grammar `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`（1～128 bytes，不 trim/normalize）。`release_descriptor_sha256=SHA256("KB:ReleaseDescriptor:v1\0" || RFC8785_JCS(document))` 是整组组件 identity，不把多个 image 误称为“一个 image digest”。入口复用平台 typed validator/JCS，并核对 Compose 同目录的 checked schema 与编译内嵌合同一致；缺文件、重复字段或合同漂移均拒绝。

宿主发布入口为 `knowledgebrain-release`（旧本机结果不代表候选或生产放行）。从审核后的候选构建并将 binary 安装到 PATH：

```bash
cargo build --locked --release -p platform --bin knowledgebrain-release
```

入口只接受显式 descriptor、env file、Compose project。以下是验收完成后的唯一发布命令：

```bash
cp deploy/.env.example deploy/.env
echo "$GITHUB_TOKEN" | docker login ghcr.io -u USER --password-stdin
knowledgebrain-release --descriptor deploy/release-descriptor-v1.json \
  --env-file deploy/.env --project-name <explicit-project>
```

添加 `--check-only` 只验证本地输入并计算 hash，不调用 Docker、不验证镜像或数据库。`--compose-file` 默认 `deploy/docker-compose.yml`，`--timeout-seconds` 默认 300，为每条 Docker 命令设置上限。

工具边界与候选验收门槛：

- **输入与隔离**：descriptor 拒绝未知/重复字段，env 拒绝重复 key，schema 须与 binary 内嵌合同一致，在执行前后及每次启动前复核；Docker 子进程仅继承访问本机 Engine 必需的宿主变量并加载显式 env file，参数不拼接 shell，错误不泄漏含密码的 Engine 输出。
- **镜像与探针校验**：解析 Compose 后为全部服务赋予显式 project 容器名与本次 attempt 标签；mode-0700 临时目录内 mode-0600 override（fsync 并在成功前核对删除）将八个服务映射到五份 exact digest 镜像（四个 Rust 组件额外写入角色 `BIN` 及原 descriptor 只读挂载），依赖镜像同样要求 digest pinned。先检查既有服务是否漂移，再 pull 并分别校验 manifest RepoDigest、本地 image config ID 与 `.Config.Image` full ref；启动顺序固定为数据依赖 → `migrator`（exit 0）→ `python-tender-init`（exit 0）→ `docreader` 及两 Python 角色健康 → `api` / `worker` / `retention`，逐服务按解析后 Compose 配置执行健康探针。
- **幂等与失败边界**：不向数据库写入 release receipt；全部服务符合时只读检查，不重跑 migrator；已有部署不一致时拒绝自动替换。失败只停止本次 attempt 且 project 一致的容器，保留既有容器与数据卷，清理失败同样返回失败。
- **候选验收**：绑定干净候选 SHA、`Cargo.lock`、真实 Docker build context 与五组件 RepoDigest（Rust builder 须包含 `include_str!` 引用的 descriptor schema 文件）；仅在专属授权环境分别验证 check-only、Compose 身份/环境/挂载、migrator 先行、依赖 readiness、同身份只读重放、失败清理、对象引用保护与最终回收。checked-in `release-descriptor-v1.development.json` 仅用于离线工具测试，不代表真实 RepoDigest。

`api`、`worker`、`retention` 都等待 `migrate` 成功。应用进程启动时只连接依赖，不执行
DDL。重启使用：

```bash
./deploy/deploy.sh up
```

对象存储使用显式 `OBJECT_DIR`，本地布局为 `<OBJECT_DIR>/objects/<文件名>`，S3 key 为 `objects/<文件名>`。不同安装之间使用独立的数据库、Redis 数据库、S3 bucket 和对象目录；同一安装的 Rust/Python 角色共用 PostgreSQL 和 Redis。启用图谱时使用独立 Neo4j 数据库。路径穿越、符号链接与 ObjectRegistry 引用保护继续校验。仅支持全新安装，不提供旧布局兼容、迁移或跨后端 reset 编排。

Redis 队列入口要求显式 `REDIS_URL`，不回退固定本机地址；Oxana 使用固定应用前缀 `kb:`，生产者和消费者必须连接同一安装的独立 Redis 数据库。

### 本地全量清理、创建、重启与日志

本地联调统一使用 `deploy/deploy.sh`：

```bash
# 永久删除本 Compose 项目的容器、网络及 PostgreSQL/Redis/MinIO/Neo4j 数据卷。
./deploy/deploy.sh delete

# 使用 Docker/BuildKit 缓存构建；未变化的层不会重新编译，再创建或更新有变化的服务。
./deploy/deploy.sh create

# 不构建、不清数据，按当前 compose 配置 up。
./deploy/deploy.sh up

# 修改 deploy/.env 后使用：不构建、不清数据，强制重建容器以重新加载环境变量。
./deploy/deploy.sh restart

# 实时查看本 Compose 项目全部服务日志；按 Ctrl+C 停止。
./deploy/deploy.sh logs
```

`delete` 不会删除 Git 工作区、Docker 全局镜像或其他 Compose 项目的数据卷，但它会删除当前本地 Compose 项目的全部数据面；只允许用于明确的本地 clean-slate 验收，不是生产清理命令。

> Oxana 的 `Job finished success=true` 仅表示消息已被 Worker 确认处理，不证明业务生成成功。招标分析与编制应核对 Python 工作流请求终态、独立复核结果与已发布版本（`tender_analysis_*` / `tender_authoring_*`）。


## 本地入口与可选网络覆盖

`deploy.sh` 叠加 `docker-compose.local.yml`：Caddy 提供本地自签 HTTPS，默认浏览器入口
为 `https://localhost:28080`（`API_HOST_PORT` 可覆盖）；证书由现有本地部署步骤准备。
基础 Compose 直接映射 HTTP API `API_HOST_PORT` 默认 28080；内部 `API_PORT` 默认 8080，
端口映射、Caddy upstream 和健康检查同步使用该值。DocReader 内部端口默认 50051，
`DOCREADER_GRPC_PORT` 同步客户端默认地址与探针。数据服务默认没有主机映射。

OnlyOffice 可选 profile 的浏览器入口为 28081（`ONLYOFFICE_HOST_PORT`）；Neo4j 仅在明确启用
knowledge profile 时启动，HTTP/Bolt 宿主端口默认为 27474/27687。本机开发栈（宿主进程直连、禁用 Compose 内部服务名）常用 loopback 地址：Postgres `127.0.0.1:15432`、Redis `127.0.0.1:16379`、对象存储 `127.0.0.1:19000`（使用 Chainguard MinIO，bucket 为 `knowledgebrain`）、前端 dev server `http://127.0.0.1:5174`（代理到本机 API）。启动前核对宿主监听及
其他 Compose 项目的端口映射；如需覆盖端口，在现有 `.env` 中设置对应变量，并同步
OnlyOffice 的浏览器 origin。
本仓库的开发 release descriptor 不能当作生产身份。
生产走上文说明的 release 工具并提供真实 descriptor；禁止以伪造摘要绕过校验。

## Python 招标任务与恢复

招标分析与编制由 Python dispatcher/worker 执行，Rust API 负责登录、项目归属、文件上传与 Word 编辑。旧 Rust `bid-authoring-v2` 队列、worker 和发布过程已删除，不能再使用旧 V2 招标运维脚本。

业务表统一由 `migrator` 执行时间戳迁移来初始化和升级；Python 的 `setup` 只检查表是否可读。Python init 仍调用 LangGraph 自带的 checkpoint 迁移，第三方内部表由该库维护，不复制到业务迁移。

失败任务通过现有重试/恢复接口继续，保留租约围栏、模型调用回执和已完成产物。Word 保存保留版本并发检查，缺少资料的响应位置继续留空。上传暂存与对象引用由业务事务登记，retention 负责无引用对象回收。

当前流程与真实验收状态见 [Python 交接文档](../docs/tender/README.md#当前状态交接)。数据库变更仅支持全新初始化，不操作或清空已有业务库。

## 健康与验收

以下列出已有的健康接口和验证入口，不代表实际运行验收。

`schema-contract` 验证全新 DDL 与重复初始化行为，旧 catalog/receipt 漂移测试已删除。对象清理验收区分交接、实际消费和最终回收；不得削弱引用保护、幂等和失败恢复断言。

- `GET /live`：进程存活；
- `GET /ready`：PostgreSQL、维护门和 queue registry 可用；
- `GET /api/v1/ops/queues`：共享平台队列（不是招投标 V1 API）；
- `crates/platform/tests/fresh_database_postgres.rs`：显式隔离空库验证当前业务表、无数据库业务授权函数与重复初始化。
- Python workflow/acceptance：隔离 PostgreSQL 验证租约、回执、归属和编制流程，合成模型测试不等于真实模型质量验收。

Release 必须由 named required jobs `schema-contract`, `queue-faults`, `outline-scripted-e2e`, `web-export-e2e`, `release-descriptor` 执行。依赖缺失、测试为零、ignored/skipped suite 或 cleanup 失败均使 job 失败；目前 CI 已接入 `schema-contract` 与 `queue-faults`，其余 required jobs 尚未齐备；只能称 development checks，不得称 release accepted。
