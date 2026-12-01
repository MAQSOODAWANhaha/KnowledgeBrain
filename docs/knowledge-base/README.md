# 知识库领域与 Crate 边界

| 项 | 值 |
| --- | --- |
| 状态 | 领域语义与 crate 结构稳定；问答 embedding 身份冻结为环境模型 |
| 服务对象 | 知识资产管理、产品问答、招投标证据检索（`crates/knowledge`） |

本文定义知识资产的归属、处理流程、Web 编制检索和 `KnowledgeRetrievalPortV3` 的边界。平台基础设施与数据库约定见 [共享平台与数据库](../platform/README.md)。

## 1. 领域模型与归属

```text
Workspace (owner_user_id)
  -> Product
       -> ProductVersion
            -> Document -> parsed Markdown / Chunk / Image derivations / indexes
            -> Wiki pages & folders（版本范围）
            -> Graph nodes & relations（版本范围）
```

- **创建人隔离**：`knowledge_workspaces.owner_user_id` 是归属根，产品、版本、资料、标签、检索与派生产物继承该归属；API Key 沿用所属用户身份，没有成员角色或独立读写分级。数据库不执行用户授权或业务函数，索引发布、任务投递与解析代次由 Rust 服务事务维护。
- **Workspace**：`kind=product_line` 为产品线空间（可多个）；`kind=company` 为公司资料空间（当前边界恰好一个）。Workspace 是知识资产边界，不是投标项目父级。
- **Product / ProductVersion**：产品线下 `kind=product` 表示可参与产品证据检索的型号；公司资料下 `kind=library` 表示资质证照、体系认证、业绩案例、服务能力等分类。`ProductVersion` 是文档、索引与 Wiki/图谱的版本范围，换手册/换证走版本生命周期。
- **Document**：解析、Markdown、chunk、图片派生内容、embedding、关键词与索引归知识库；`index_ready` 描述知识资产是否可检索。解析与后处理由 Oxana 队列驱动（`ingest.rs` 负责 convert/fanout/delete/reparse，`pipeline.rs` 负责 summary/questions/image/post_process/extract/wiki/datatable）。

### 资料怎样进入编制

```mermaid
flowchart TB
  accTitle: KnowledgeBrain 当前的资料与编制查询路径
  A["产品线里的型号手册"] --> V["选定产品或资料版本，登记原件"]
  B["公司资料里的资质或业绩"] --> V
  V --> D["按格式解析，生成正文、结构单元和图片"]
  D --> C["切分正文，按配置做 OCR、描述和派生处理"]
  C --> I["发布本代次可检索的块和索引"]
  T["编制执行、查询意图和显式所选版本"] --> S["Rust 校验任务归属与版本，调用 assembly_pg"]
  I --> S
  S --> M["Python 冻结命中片段，按需取原件并核对摘要"]
  M --> W["编制按条款复核、采用，或保留待补项"]
```

### 与 WeKnora 的实现对照

源码基线为 KnowledgeBrain `48ec1fe` 和 WeKnora `c3786353b`。下表描述两边已有的能力。组合方式、目标流程图和验收条件见 [知识资料与投标证据融合计划](../../plans/knowledge-evidence-integration.md)。

| 业务环节 | KnowledgeBrain | WeKnora |
| --- | --- | --- |
| 归类与接入 | 手册归到型号和产品版本，证照、业绩归到公司资料分类和版本。文件格式另行决定解析器，标签可用于筛选。支持外部资料来源身份（`source_key`）、增量游标、幂等重放与删除可见性策略（`disable`/`soft_delete`/`retain`），以及版本级高频标准问答 FAQ 条目（`chunk_type=faq`，作为检索线索不替代原件举证）。[增量同步与 FAQ](../../crates/knowledge/src/maintenance.rs) | 以知识库、目录和标签组织文档，FAQ 可作为独立条目。连接器按来源身份和游标同步新增与修改，并按配置处理来源删除。[数据源同步](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/datasource_service.go) |
| 格式与跨页表格 | 默认 PDF 走 builtin，Office 走 anydoc。builtin 保留页内网格、合并格和表的位置，原生 PDF 网格按物理行顺序记录渲染正文的 UTF-8 区间，Markdown 分隔行只用于展示。相邻页有线表在页边及列线对齐、首行标签相同且均不含数字、两页同一标签列下方都有数值时记录续表关系。首行以外的重复数据保留各自的物理行。续表关系随来源合同进入解析清单。自托管 Paddle 核对 PDF 页数并按页解码正文、布局和图片。布局块文字在同页有唯一匹配时保留以左上为原点的归一化区域，重复文本保留页级定位。损坏的回包进入解析失败路径。[格式路由](../../crates/knowledge/src/process.rs) · [续表判定](../../services/docreader/parser/continuation.py) · [渲染映射](../../services/docreader/parser/source_contract.py) · [清单写入](../../crates/knowledge/src/ingest.rs) · [Paddle 读取](../../crates/docparser/src/http_engine.rs) | 可按格式选引擎。PaddleOCR-VL 适配器请求重组页面和合表，并逐页读取正文、图片及布局结果。实际合表效果取决于服务输出。[Paddle 适配器](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/infrastructure/docparser/paddleocr_vl_converter.go) |
| 切分与引用 | 支持按标题、结构或分隔符切分。父子切分默认关闭，开启后可将块关联到来源单元。子块依据父块真实原文范围计算坐标，跳过只含补写表头的窗口。父块保留阅读窗口，显式 token 预算按语言折算为字符上限，约束包括文档标题与上下文的检索输入。[版本默认值](../../crates/knowledge/src/store.rs) · [切分策略](../../crates/knowledge/src/chunker/strategy.rs) · [父子配置和来源映射](../../crates/knowledge/src/chunker/mod.rs) | `mapChildrenToSource` 扣除补写表头占用的展示字符，舍弃只含补写表头的子块。父块保留阅读窗口，子块继承 token 配置，合并标题上下文后按语言估算的字符预算再切分。[坐标换算](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/infrastructure/chunker/splitter.go) · [父子切分](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/infrastructure/chunker/strategy.go) |
| 扫描件与图片 | 区域 OCR 检查相邻区域的重叠文字，完整 OCR、部分 OCR 和图片描述分开记录。图片证据有对象摘要和尺寸。已绑定的原图位置随 OCR 候选返回，同一图片只有一个可核实出现位置时，V3 媒体冻结该物理页及可用区域。[区域识别](../../crates/knowledge/src/enrichment/regions.rs) · [图片证据写入](../../crates/knowledge/src/catalog/chunks.rs) | 可按每张图的属性和配置选择 OCR，分别索引文字与描述。配置视觉向量模型和相应索引后，还可按图像内容召回。[逐图决策](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/image_attr_decision.go) · [图像索引](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/image_multimodal.go) |
| 召回与出处 | 普通命中带块类型和文本区间。编制候选冻结实际命中的来源类型、发布代次和可核实的位置。原生表定位使用页、表与行号，图片定位使用同一图像对象在原件中的位置。缺少映射时只展示已知范围。Web 编制与严格 V3 的入口见下文。 | 关键词和向量双路可用加权倒数排名融合（RRF），再按配置重排、去重并补父块或邻块，回答可附来源块。[排名融合](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/knowledgebase_search_fusion.go) · [上下文扩展](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/chat_pipeline/merge.go) · [回答引用](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/chat_pipeline/citation_sources.go) |
| 重解析与维护 | Worker 写 `{file_hash}.{document_id}.{attempt}.md`，详情按同一已发布代次读取正文和块，区分当前尝试与发布代次。重解析入队会关闭该文档的实时检索。版本克隆的 `keep` 分支在复制索引的事务内将来源文档及已发布代次写入后处理任务。后处理从该代次复制正文和清单，再发布新文档。来源产物缺失或校验不通过时，新文档另起解析尝试。人工修订 OCR 或块内容时保留首次原始正文（`original_content`）、逐次修订历史与局部索引刷新状态（`refreshed`/`failed`），只重算受影响单块的向量与全文索引，不重跑整篇文档也不改写历史投标冻结件。[写入](../../crates/knowledge/src/ingest.rs) · [详情读取](../../crates/api/src/routes.rs) · [详情块](../../crates/knowledge/src/catalog/chunks.rs) · [检索代次](../../crates/knowledge/src/search/hybrid.rs) · [重解析](../../crates/knowledge/src/catalog/document.rs) · [版本克隆](../../crates/knowledge/src/clone/mod.rs) · [局部修订与维护](../../crates/knowledge/src/maintenance.rs) | 可修订块、刷新派生内容和重建索引，按内容修订身份识别已过时的处理结果。[块修订](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/chunk_write.go) · [文档处理](https://github.com/Tencent/WeKnora/blob/c3786353b79b0541ebd5c37b40b6fbd905053ef6/internal/application/service/knowledge_process.go) |

## 2. 与招投标及平台的边界

- **招投标不侵入知识库**：招投标不直接 join `knowledge_*` 表，不把招标文件、投标人补图或 submission artifact 写入知识库 `knowledge_documents` 或产品索引，也不复用知识库解析状态机；招投标只消费检索端口返回并冻结自己的证据产物（见 [招投标工作流](../tender/workflow.md)）。
- **知识库不感知投标状态**：知识库不读取 `tender_*` 表，不接收或保存招投标 Candidate / EvidenceBundle / MatchingReport / 人工选择，也不因招投标状态改变自身 Document 生命周期。知识库单测不替代完整编制验收，编制验收状态见 [招投标入口 · 当前状态](../tender/README.md#当前状态交接)。
- **共享平台边界**：鉴权、队列运行时、ObjectRegistry、审计与可观测性归 [共享平台](../platform/README.md)。

## 3. 产品问答、Web 编制检索与严格证据检索

- **产品问答**使用通用检索。普通 `assembly_pg` 将 PostgreSQL `ts_rank_cd`（默认 `D=0.1` 量纲）经单调饱和校准 `r / (r + 0.1)` 映射到 `[0, 1)`，分别按 `vector_threshold` 与 `keyword_threshold`（默认 `0.15` / `0.3`）过滤；单路过阈值保留该路原分，双路同时过阈值按有界 Noisy-OR `1 - (1 - v)(1 - k)` 融合，再施加业务权重、按块去重。[普通检索实现](../../crates/knowledge/src/search/mod.rs) · [SQL 混合召回](../../crates/knowledge/src/search/hybrid.rs)
- **Web 编制**通过任务专用的内部路由查询。路由核对执行归属和所选 `product_id`、`version_id`，选定版本须处于 `active`，可以是非当前版。每个查询对每个所选版本调用 `assembly_pg`，最多取 8 个命中。Python 将命中保存为 `usage=reference`，需要证明原件时从同版可读文档下载并校验 SHA-256。写作与复核决定片段能支持哪一项要求。[任务路由](../../crates/api/src/tender_knowledge.rs) · [候选冻结](../../services/docreader/integrations/authoring_knowledge.py) · [编制查询约定](../tender/field-dictionary.md#有限检索计划与真实接口)
- **严格证据检索**使用第 4 节的 V3 合同，按请求范围、检索策略和模型修订身份返回可校验的引文与媒体绑定。[V3 适配器](../../crates/knowledge/src/knowledge_retrieval_pg/mod.rs)

两类向量索引共用环境 embedding 模型（`KNOWLEDGEBRAIN_EMBEDDING_MODEL`）。知识库启用时，API 和 Worker 就绪均要求配置 embedding URL 与模型。

- **产品问答向量**：存于 `knowledge_chunk_embeddings`，版本身份为 `knowledge_product_versions.embedding_model_id`，写入前由 `freeze_version_embedding_model` 冻结为 `platform::embedding_model()`；空值和历史 `stub-emb` 不是模型名，`embed_http` / `embed_index` 不接收外部模型参数。
- **招标 V3 向量**：存于 `knowledge_chunk_vector_indexes`，身份为不可变 `knowledge_embedding_revisions`；同一版本上已有 `knowledge_product_version_embedding_bindings` 时，其 `provider_model_identifier` 必须等于环境模型。
- **不自动重建历史索引**：未绑定模型却已有问答向量时，拒绝继续写入、拒绝用环境模型查询。

## 4. KnowledgeRetrievalPortV3

`retrieve_evidence_v3(KnowledgeEvidenceScopeV2) -> KnowledgeEvidenceBatchV3` 是返回 schema 3 严格证据批次的端口。请求表达冻结检索范围、requirement 文本/身份、版本选择和检索 policy 身份。投标执行授权、候选采用和报价归招投标域。

```text
KnowledgeEvidenceBatchV3
  schema_version = 3
  eligible_versions: EligibleEvidenceVersionV1[]
    (product_id, product_version_id, workspace_kind=product_line|company, frozen_display_name)
  hits: KnowledgeEvidenceHitV3[]
    (schema_version=3, document_id, source_chunk_id, product_id, product_version_id,
     workspace_kind, frozen_document_display_name, chunk_utf8, chunk_sha256, chunk_byte_length,
     quote_start_offset, quote_end_offset, offset_unit=utf8_byte, retrieval_rank,
     retrieval_raw_score, retrieval_contract_version=knowledge-evidence-v2,
     media: KnowledgeEvidenceMediaV1?)
```

### 端口与图片证据不变量

- `eligible_versions` 返回本次显式选择中符合 `workspace_kind` 与产品类别的版本集合，独立于命中配额。产品线对应型号版本，公司资料对应资料库版本。[范围筛选](../../crates/knowledge/src/knowledge_retrieval_pg/mod.rs)
- 每个 hit 必须属于同 batch 的 `eligible_versions`；`eligible_versions` 非空且 `hits=[]` 为合法结果（调用方记为 `NO_EVIDENCE`，不得误判为无 eligible 范围）；`company` hit 不构成产品排名。
- 精确匹配在归一化的块文本中查找归一化后的整条要求。语义检索将向量和关键词命中归并到可信来源，再按两路排名做倒数排名融合（RRF），有候选时调用重排。[严格检索](../../crates/knowledge/src/knowledge_retrieval_pg/mod.rs) · [来源归并与排名融合](../../crates/knowledge/src/knowledge_retrieval_pg/semantic_v2.rs)
- V3 校验冻结块的 SHA-256、字节长度与引文范围 `[0, chunk_byte_length)`。引文覆盖整个块，调用方可以独立回读已冻结的字节。[引文校验](../../crates/knowledge/src/knowledge_retrieval.rs)
- V3 只接受正文、父正文和已建立可信 `knowledge_image_chunk_links` 的 OCR 块。`source_type=image_ocr` 携带不可变 `media`，含对象引用、摘要、媒体类型、尺寸与冻结文件名，页码和区域为可选值。正文与父正文的 `media` 为 `null`。[证据类型与校验](../../crates/knowledge/src/knowledge_retrieval.rs)
- 图片摄取在同一事务发布 chunk、embedding、`knowledge_image_artifact_revisions`、`knowledge_image_chunk_links` 与 `knowledge_image_artifact` 对象引用；输入 OCR 图片身份固定为 `objects/{sha256}`，digest、格式、尺寸、ObjectRegistry `byte_length` 与幂等冲突全部 fail-closed。live 资料退休时图片对象引用继续保留不可变对象；media 存在不代表正文 DOCX 已包含图片。

## 5. `crates/knowledge` 真源与目录边界

真源是 **PostgreSQL**，任务协调是 **Oxana 队列**，没有进程级内存库。`DocJob` / `WikiJob` 仅代表单次 job 的工作行集：SQL 读入 → 纯函数处理 → SQL 事务写回 → 按需 enqueue 下一队列。

```text
crates/knowledge/src/
  lib.rs                    薄门面：显式 pub use，禁止 glob，不转发 platform
  catalog/                  知识资产 SQL（workspace / product / version / document / chunks / spans / tags）
  identity/                 platform_users / platform_api_keys 读写 SQL 辅助
  ingest.rs                 convert / fanout / kb delete / reparse
  pipeline.rs               解析后队列 job（summary / questions / image / post_process / extract / wiki / datatable）
  job.rs                    DocJob、WikiJob
  process.rs                解析引擎与切块覆盖
  obs.rs                    span 只写 PG
  chunker/                  切块
  enrichment/               OCR / 摘要 / 问答
  index/                    关键词与向量写入
  search/                   通用检索与产品问答，Web 编制复用 assembly_pg
  knowledge_retrieval.rs    投标证据端口 DTO/trait
  knowledge_retrieval_pg/   Postgres 适配
  knowledge_index_v2/       语义索引子模块（入口 knowledge_index_v2.rs）
  wiki/                     Wiki 算法；SQL 在 wiki/sql.rs
  graph/                    图谱算法；SQL 在 graph/sql.rs
  clone/                    版本克隆
  maintenance.rs            人工块修订与局部索引刷新、FAQ 条目、外部来源增量同步与删除策略
  models/                   LLM HTTP
  workflow/                 知识库异步工作流（入口 workflow.rs）
  store.rs                  领域 DTO（无 HashMap 内存库）
  status.rs                 ParseStatus 等枚举
  persistence_api.rs        列表/slug 等只读 API SQL
  formula.rs                子任务计数
```

版本级 FAQ 和外部同步操作共同使用 `maintenance::VersionScope`。API 从认证用户和路由提取用户、产品与版本 ID，维护服务用该范围核对归属后再读写。

外部同步先按请求顺序处理新增与更新，再处理删除。成功的条目逐项持久化，整个批次成功后才推进来源游标。条目提交时锁定来源并复核起始游标、删除策略和已读条目；冲突返回后可读取当前来源并重新同步。失败后重试沿用已提交的条目状态。向量计算在写事务外完成。

FAQ 更新先准备局部索引，再在同一事务写入条目、正文、索引和修订。刷新失败时独立记录失败修订，继续使用原条目和原索引。

### 禁止项与验证口径

- 禁止新建第二个 knowledge crate、恢复 `persist.rs`、引入 `Store` HashMap / `hydrate_document` / `hydrate_version` / `write_back` 或 Redis 文档缓存。
- 禁止为速度把投标 V3 改成 ANN / 过采样召回或新增独立向量库；禁止用空值或 `stub-emb` 冒充真实 embedding 模型。
- 网络转换必须携带调用方 `CancellationToken`（`convert_with_cancel`、anydoc→builtin 回退、`convert_tender_source`、HTTP 引擎）。
- 回归检查：`rg 'Store::default|hydrate_version|hydrate_document|write_back' crates/knowledge crates/worker` 为空，`rg freeze_version_embedding_model crates/knowledge` 命中 `ingest.rs` 与 `pipeline.rs`，`embed_index(` 不带模型参数。Web 编制回归覆盖任务选版与候选冻结，V3 回归覆盖引文和媒体合同。
