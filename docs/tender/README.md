# 招投标文档入口

分析走 `register → freeze → extract → verify → confirm`，确认后是 `analysis-ready`。编制是独立管道，先跑大纲执行，再跑正文执行，产出可编辑 DOCX 并经 ONLYOFFICE 编辑、保存与同版 PDF 出件。

| 内容 | 文档 |
| --- | --- |
| 流程节点、模型调用、编制架构与证据/模型层接口 | [业务工作流与架构](workflow.md) |
| 字段、类型、枚举与协议合同 | [字段字典](field-dictionary.md) |
| 工作台交互、来源格式进 Word 与 ONLYOFFICE 保存/PDF | [工作台与 Word 编辑](workbench.md) |
| 业务验收线与合成语义评测 | [验收与语义评测](acceptance.md)（语料：[semantic-cases.json](semantic-cases.json)） |
| 本机启动、CLI 运维与自动验收命令 | [运行手册](runbook.md) |
| 当前活跃未关闭缺陷清单 | [问题记录](bug-fix.md) |

## 当前状态（交接）

动态进展只维护在本节（不抄 run id、Token 或套件次数）；证据统一保存在仓库外 `/opt/workspace/kb-tender-evidence/`。

- [BUG-371](bug-fix.md#bug-371原件交接失败时从冻结清单消失) 的隔离验收覆盖原件交接失败、同一文件恢复、未就绪清单及浏览器刷新。故障注入和首装迁移的回执位于仓库外 `/opt/workspace/kb-tender-evidence/source-handoff-hwsVeWeL/`。
- 架构收口的隔离回执位于仓库外 `/opt/workspace/kb-tender-evidence/architecture-closure-20261130/`，含编制领取围栏、知识库维护写入、只读工作台和 Word 显式导入。发布描述符的本地检查使用开发样本，默认分支镜像的真实摘要由 CI 生成与校验。
- Word 历史按需读取和目录模块拆分的隔离回执位于仓库外 `/opt/workspace/kb-tender-evidence/word-history-directory-20261130/`。
- **真实文件验收**：四份真实成品（Bidding、安服、111、222）的最低验收线仍是 **0 / 4**，离线单测不能代替。
- **分析主线**：`verify` 只发 `review`（`locate`、`associate`、`joint` 已退役），缺页和漏报原子由宿主记待核；分析、编制与已保存 Word 复核默认并发统一为 `6`。PDFium 合成占位空格过滤与 [BUG-313](bug-fix.md#bug-313表格序号混入事项的数量字段)/[BUG-314](bug-fix.md#bug-314未经允许转包的合同后果错绑到另一解除条件)/[BUG-316](bug-fix.md#bug-316授权清单的技术量值因字形断开而保留错误空白)/[BUG-318](bug-fix.md#bug-318履约交付的应急预案归入投标提交文件)/[BUG-319](bug-fix.md#bug-319小微企业价格扣除事项缺少本条政策依据)/[BUG-320](bug-fix.md#bug-320第三方盖章文件的举例被列为必交材料)/[BUG-342](bug-fix.md#bug-342v2-文本抽取省略系统提示词-schema-导致兼容网关下大量合同违例与丢项) 已合入代码并在安服受影响分包对比实测中显著收敛合同阻断项，全量重跑闭环仍待执行。
- **安服**：最近一份完整隔离核验是 S1/D8，未确认、未采用。S1/D9 同源纠正草案已在 D8 冻结件上通过 CLI 与 Worker 校验；公开终版已按登记路径重新冻结，未核实补遗记为缺件，尚未核实的补遗保持未决。默认要求链已跑通安服新一轮端到端全流程（分析→大纲→全编制→导出），在 [BUG-341](bug-fix.md#bug-341纯标题去重章节的首个目标丢失-word-书签导致定位和覆盖评测报缺) 与 [BUG-347](bug-fix.md#bug-347acceptance_eval-将响应不足的-coverage_unsupported-误判为编造违规) 修复后，多级大纲空位重导与全编制产出均通过离线 `acceptance_eval` 全部四项机器检查（零缺目标书签、零缺已放置事项、原式表全匹配并保留线宽，`removed_by_review` 与 `unmet_by_review` 单独审计），仍待人工标注负责人确定、企业资料补齐及同版 ONLYOFFICE 实测回执。
- **W2 一条要求链（`single_requirement_chain_v1`）**：有冻结来源的自动大纲统一走这条链（旧目录大纲链已清理下线）。工作台分析页运行/失败态、物理页码/标题路径定位、失败原因与必填恢复提示（[BUG-344](bug-fix.md#bug-344招标解读页把分析中分析失败显示为待人工确认并显示内部输入缺失提示)~[BUG-346](bug-fix.md#bug-346分析失败恢复不给故障原因理由必填未提示恢复成功后显示矛盾提示)）、大纲编排「项目背景选择」抽屉（经既有 `source_additions[].project_context_excerpts` 保存并在含补遗/澄清时提示禁选）以及 W3.3 编制待核队列与处理时长统计均已接入并完成模拟 E2E。安服六张冻结原式的空位核对稿已在隔离 ONLYOFFICE 保存、重开并导出同版 PDF。真实企业资料与工作台全链路业务验收待完成。
- **四份真实招标文件回归**：`安服.pdf`（含样例资料）、`BiddingFile.pdf`、`111.pdf`、`222.pdf` 均已跑通含完整模型分析台账的端到端全链路（`freeze → extract → verify → outline → authoring → DOCX → ONLYOFFICE PDF`），并在 [BUG-350](bug-fix.md#bug-350格式章节外同页或跨页多张补位表复制窗口重叠导致编译拒收整份大纲)、[BUG-362](bug-fix.md#bug-362-编制检索可能漏报资料或将引用指向错误表行)~[BUG-366](bug-fix.md#bug-366仅见于格式目录页的章节被按页码顶到第一章前并向下抄录相邻目录条目为正文) 及 [BUG-349](bug-fix.md#bug-349一份-118-页招标文件产生-361-条人工待确认问题多数是分包视野造成的噪声) 后端降噪后完成四份全量复验（回执见仓外 `/opt/workspace/kb-tender-evidence/e2e-full-suite/`、`/opt/workspace/kb-tender-evidence/e2e-bug362-365-regression/`、`/opt/workspace/kb-tender-evidence/e2e-bug349-bidding/` 与 `/opt/workspace/kb-tender-evidence/e2e-bug349-suite/`）：四份文件均通过 `acceptance_eval` 全部 4 项机器检查（零漏项、原式表全匹配、零编造违规、零 `U+FFFE`）并由本地 ONLYOFFICE 成功导出 PDF；四份文件的 `human_issue_ids` 均较基线大幅收敛（空装饰图误报归零、重复 `unresolved_source_range` 消除、同套跨章引用误报大幅下降、格式目录页插队问题消除，外部缺件与实质条款冲突完整保留）。仍待真实企业资料联调、人工覆盖/真实性抽查及工作台 `BUG-344`~`BUG-346` 真实环境核验（见 [BUG-249](bug-fix.md#bug-249-bidding-原生字形软连字符占位符-ufffe-触发-word-xml-导出失败)、[BUG-250](bug-fix.md#bug-250原文原子未列全时整包拒收并再发模型)）。

### 知识资料融合验证

基线为 KnowledgeBrain `48ec1fe` 和 WeKnora `c3786353b`。以下实验使用合成手册和扫描件，回执目录为 `/opt/workspace/kb-tender-evidence/knowledge-weknora-48ec1fe/`。

| 核验路径 | 已观察到的结果 | 回执（相对证据目录） |
| --- | --- | --- |
| 原生 PDF 与跨页续表 | 同一份两页 PDF 中，KnowledgeBrain builtin 保留数值、单位及两张三列网格。两表靠页边时识别出一条续表关系和一行重复表头，移到页中后分开。WeKnora builtin 在该样本上丢了两个单位。两边的扫描对照均输出页图。 | `evidence/KnowledgeBrain.json`、`evidence/WeKnora.json`、`validation/pdf-row.json` |
| 长表子块坐标 | 640 行长表切为 82 个子块。计入重叠的 883 次行标记中，基线实现有 116 次落在声明区间外，另有一个子块越界。仓库外原型对同一切分输出应用 WeKnora 的表头坐标换算，两项均为 0，640 行全部保留。48 行短表的错位从 44 降到 0，含中文及 emoji 的 CRLF、LF 两组分别从 175 降到 0。 | `validation/results.json` |
| 固定版本的编制检索 | Python 编制消费者经真实 Axum 路由访问隔离 PostgreSQL，以两份 PDF 的表行预置关键词索引。当前指向新版时，选旧版得 55 dB，选新版得 65 dB，下载原件的 SHA-256 均匹配。旧任务请求未选新版返回 404，不存在的词在两版均记为 `knowledge_no_hits`。独立回读原件都定位到第 2 页，编制候选没有返回物理页或表行。样本只支持数值和单位，“额定工况”仍需补证。 | `validation/scope-acceptance.json`、`validation/pdf-row-current.json`、`validation/scope-postgres-test.txt`、`validation/authoring-tests.txt` |
| 适配器与衍生候选 | 向 KnowledgeBrain 自托管 Paddle 适配器回放含逐页正文的 HTTP 200 响应，得到空正文且适配器错误字段为空。另向编制消费者提供 `chunk_type=question` 命中，产出 `usage=reference` 候选，定位未保留块类型。两者均为受控回放。 | `evidence/paddle-probe.txt`、`evidence/authoring-candidate.json` |

同一基线的独立复核使用两份新造的两页 PDF 和切分器探针。下表的回执位于 `/opt/workspace/kb-tender-evidence/knowledge-report-review-vF5zoY/`。

| 核验路径 | 已观察到的结果 | 回执（相对复核目录） |
| --- | --- | --- |
| 页边异表、重复数据行 | 相同列宽的参数表和证照表得到一条续表关系。另一份 PDF 的两页都以同一表头和一行 `Noise / 55 / dB` 开始，解析器把两行都计为重复表头。两份样本中，KnowledgeBrain 均保留各页网格，每张表只有一个渲染区间，续表关系位于解析元数据。WeKnora builtin 在这些样本的 Markdown 中保留了数值，丢失了单位列。 | `different-headers.pdf`、`same-first-data.pdf`、`pdf-counterexamples.json` |
| 子块坐标与预算 | 独立复现长表的 883 次行标记、116 次错位和 1 个越界块。即使直接给子块配置 10 token（中文估算为 15 字符），切分器仍将 240 字的无分隔符输入输出为一个子块。此次只执行切分。 | `chunk-probe.txt` |
| 编制选版与知识消费者 | 隔离 PostgreSQL 用例确认旧版仍可读时可取同版元数据，未选版本、已归档版本和不可读文档均被拒。另有 55 个编制检索、原件和续表 Python 用例通过。 | `postgres-selected-versions.txt`、`python-selection-and-continuation.txt` |

P0 修复后的回执位于 `/opt/workspace/kb-tender-evidence/knowledge-p0-vONSFd/`。采用模拟企业 Sample Instruments Ltd. 的 KB-X200 手册与公司资质，来源文件、保存稿和两版比对总回执位于该目录的 `business/acceptance/`。编制查询读取隔离数据库中执行实际选定的型号和公司资料版本。

| 核验路径 | 修复后的观测 | 回执（相对 P0 目录） |
| --- | --- | --- |
| 解析与索引 | 原生 PDF 续表保存每张表的独立行区间，页边异表和相同数据行各有身份。逐页 Paddle HTTP 回放覆盖正文、区块、图片和缺页。含内容的 PDF 收到空结果时，真实 Worker 留下错误并关闭索引就绪。无分隔符内容及预分段资料送入索引的实际文本（含标题）通过配置预算检查。 | `pdf-green.txt`、`layout-green.txt`、`index-budget-red.txt`、`index-budget-green.txt` |
| 长表定位 | 修复后的生产切分器对另一组 640 行长表、48 行短表及带中文、emoji 的 LF 和 CRLF 表格进行逐块回读。所有标记都落在所属原文区间内，全部原始行均被覆盖。 | `long-table/rows.rs`、`long-table/rows.json` |
| 发布与选版 | 隔离 PostgreSQL 和 API 验证同摘要两文档、首轮尚未发布、失败重解析和归档授权。克隆固定复制开始时的发布代次，原文档随后发布新代次仍能复核旧内容。来源清单损坏时，目标另起解析且暂存块对外不可见。 | `db-final-owners.txt`、`db-final-scope.txt`、`db-final-clone.txt` |
| 手册与成稿 | 两版 PDF 经过原生 DocReader gRPC、Rust Worker、关键词索引、按任务授权的 HTTP 和 Python 编制消费者。两份 DOCX 的噪声分别为 55 dB 和 65 dB，均回到所选手册第 2 页表格第 2 行。覆盖结算保留额定工况缺口。 | `business/acceptance/old.pdf`、`business/acceptance/new.pdf`、`business/acceptance/acceptance.json`、`business/acceptance/old-basis.json`、`business/acceptance/new-basis.json` |
| 扫描资质与图片位置 | 公司证照 PDF 只有像素。Worker 将实际页图送到本机 Tesseract 测试端点，候选记录第 1 页与同版原件摘要。对 DOCX 内嵌图片重新 OCR 检出同一证号。独立的普通检索和严格 V3 测试覆盖同图多页、唯一局部区域以及整页扫描的页级回退。 | `business/acceptance/qualification.pdf`、`business/acceptance/ocr.json`、`ocr-tests/red.txt`、`ocr-verify-final.txt` |
| Web 选版与采用依据 | Chromium 从真实 API 目录分别选择 KB-X200 的旧版或新版及公司资质版本。编制按钮提交的两个版本 UUID 与对应测试执行中的选择一致。依据面板用该次冻结件展示手册、资质和第 2 页的参数行。周边项目视图和提交回执使用工作台夹具。 | `business/acceptance/browser/old-selection.json`、`business/acceptance/browser/new-selection.json` |
| 保存后回查 | 两版 Word 均在独立 ONLYOFFICE 中编辑、保存、重开并导出 PDF。已校验最终保存回调签名和文件摘要、两条采用书签、正文参数，以及嵌入资质图像。从两份 PDF 第 2 页单独截取证照区域，再读出证号及有效期。 | `business/acceptance/old-editor-audit.json`、`business/acceptance/new-editor-audit.json`、`business/acceptance/saved-pages.png` |

任务选版与模型的编制和复核答复由测试输入固定，资料绑定、原件冻结、覆盖结算与 Word 导出运行项目代码。浏览器在两份保存稿封面写入模拟复核文字，以确认最终保存版本确实包含编辑。OCR 使用本地引擎，Paddle 服务报文来自回放。模型自主选材的模拟验收见下文工作台回执。部署环境的正式项目放行按实际投标资料核验。召回融合和重排收益属于 P1。[实施与验收顺序](../../plans/knowledge-evidence-integration.md#交付顺序与验收)

此工作树通过全栈 `pre_push_check.sh --all`（`prepush-final.txt`）。Rust 工作区单测、显式启用的 PostgreSQL 发布/克隆/授权/向量测试、Python 3.11 单测与 wire fixture（3168 项）、Python 工作流与验收（367 项）、Web 单测（59 项）及 Chromium E2E（152 项）通过。三处旧断言同步了已生效的空大纲响应字段和配置漂移的终止回执。基线复现与最终结果分别见 `base-empty-outline.txt`、`base-recovery.txt`、`rust-final-workspace.txt`、`py-final-unit.txt`、`py-final-integration.txt`、`web-final-e2e.txt`。

#### P1 工作台真实模型基线

隔离工作台按项目部署文件解析的设置使用 `codex/gpt-6.1-terra`。原始格式与对照格式各用一份保存的大纲，两轮只切换 KB-X200 所选手册版本，共用公司资质。四份 Word 均通过工作台版本下载入口取回、校验摘要并从该版本导出 PDF。回执和成品位于 `/opt/workspace/kb-tender-evidence/knowledge-p1-model-idiMsg/`。

| 核验对象 | 实测结果 | 仓外回执 |
| --- | --- | --- |
| 原始格式中的技术与资质条款 | 两条有效要求都挂到了人工填写的原式。两份稿件各有一次结构核对，知识查询、资料采用及正文写作调用均为零。原稿只保留要求说明，两版都没有采用手册数值或附入证照。 | `terra-old-audit.json`、`terra-new-audit.json`，见 [BUG-363](bug-fix.md#bug-363-格式说明已关联技术或资质要求编制仍跳过知识检索和正文写作) |
| 开放方案对照 | 保留全部采购需求段落，仅替换投标格式章节为开放编写的方案。每个版本发起 2 条查询、冻结 12 个去重候选，真实执行依据选择、写作及复核。回执指出手册印有模拟数据标识、证书印有无效声明，两份稿均保留待补。资质要求本身未绑定到可取原件的附件位置，两轮取得的证明原件均为零。 | `control/design.json`、`control/terra-old-audit.json`、`control/terra-new-audit.json` |
| 按执行授权直接复查 | 用原始任务中已提取的两条要求发起独立查询。旧版与新版的正确物理表行在对应版本内均排第 1，扫描件的完整 OCR 均排第 2。两次越过手册选版的请求均返回 404。两个手册原件均无额定运行工况。 | `controlled-retrieval.json`、`verified-results.json` |
| 有界排名对照 | 在两个所选版本和一份公司扫描件上对照实际索引的词面匹配及双路 RRF。另在两种选版各自已召回的候选并集上运行一次 Terra 排序，正确原文均排在相应问题的首位，并保留工况及资质有效性缺口。当前样本量和候选边界仅支持这组复查。 | `ranking-comparison.json`、`terra-rerank-diagnostic.json` |

运行前，原有共享容器仍加载旧 Luna 模型名，旧路由产生了 HTTP 404。Terra 对照按当前部署文件新建执行，两组业务模型请求的回执单独汇总。扫描链路用一个不向模型透露答案的随机字符图片实测，确认当前 Terra 端点能读图后，在隔离知识 Worker 显式设置 `KNOWLEDGEBRAIN_CHAT_SUPPORTS_IMAGES=true`。对照格式另有一条分析复核记录，保留了“采购一台”的数量遗漏。原始项目与对照项目的参数和资质两项由同一组资料核对。

#### 工作台选版与资料用途复验

模拟企业 Sample Instruments Ltd. 的 KB-X200 两版手册和资质扫描原件记在 `/opt/workspace/kb-tender-evidence/knowledge-bug363-Fg6Pjw/inputs/`。隔离工作台在同一项目的大纲修订上分别选 Rev 1.0 或 Rev 2.0，均选同一公司资质版。以下回执相对于同级 `purpose-check/` 目录。四次正文执行的模型回执均为 `codex/gpt-6.1-terra`，每次有两条检索、十二个去重候选，以及结构核对、依据选择、两次写作和一次复核。请求标识、模型和图像数量见 `model-receipts.json`。

| 招标条款或核验对象 | 在工作台与保存稿中核实的结果 | 仓外证据 |
| --- | --- | --- |
| 要求实际手册及有效资质 | 原格式的两条要求各有应答位置。手册第 2 页的噪声行和第 1 页的资质扫描均已命中，附件查询取得了扫描原件。两次执行均保留缺口，正文没有把模拟参数写成产品承诺，也没有附上无效资质。 | `terra-old-audit.json`、`terra-new-audit.json` |
| 要求按选版摘录样件并附原件 | 两次均从所选手册第 2 页第 1 表第 2 行回读 Noise。旧版写入 55 dB，新版写入 65 dB，额定与适用工况均待补证。两稿都写入证号 SIM-QUAL-2026-017 和有效期 2028-06-30，保留样件无效声明。所附扫描原件的摘要与入库原件一致。 | `verified-business.json`、`sample/terra-old-audit.json`、`sample/terra-new-audit.json` |
| 非当前版选用与附件用途 | 修复前旧版把“非当前”误判为“选版待确认”，格式位置也把供核对的样件写成正式证明。复验稿及复核回执中这两项误报均消失。旧版的文本复核仍把附件评为部分支持，理由是复核输入没有展示附件页面。新版评为支持。 | 上级目录的 `sample/before-selection/terra-old-audit.json`、`sample/terra-old-audit.json` 和本目录的 `verified-business.json` |
| 有字段引文，原件下载失败 | 在原件不可读、索引仍可查的隔离场景中，只选公司资质版本。正文从已绑定的 OCR 片段写入证号与有效期，Word 的附件数为零。覆盖结算保留已采用片段，记录原件不可用、附件待补及部分支持。原件恢复后重新核对了摘要。 | 上级目录的 `missing-original/result.json`、`missing-original/missing.docx`，本目录的 `attachment-dispatch.json` |
| 编辑保存后查原图 | 两版样件摘录稿均在 ONLYOFFICE 编辑、保存并重开。按版本下载 DOCX 核对摘要、标记、书签、数值和嵌入图。从两个保存版本各导出 PDF，在第 3 页的独立图像区域读回证号、有效期和无效标识。 | `editor-old.json`、`editor-new.json`、`sample/edited-old.docx`、`sample/edited-new.docx`、`验收/` |

本组验收覆盖参数与附件两条要求。原项目的采购数量遗漏仍在分析待核中，样件演练的共同编制说明留在未归入响应表区。不同型号、例外条件与无命中问题的排序对照见 [P1 模拟召回评测](#p1-模拟召回评测)。[验收标准](acceptance.md) · [实施计划](../../plans/knowledge-evidence-integration.md#p1-和-p2)

全栈 `pre_push_check.sh --all` 通过。Python 3.11 单测与 Excel wire fixture 共 3178 项通过，隔离 PostgreSQL 与 Redis 的工作流及验收共 367 项通过。选版标记、附件用途和缺原件时的写作入口均有修复前失败的断言，另覆盖未关联的资料不会触发附件写作。回执见 `final-prepush.log`、`unit.log`、`integration.log`，以及上级目录的 `selection-red.log`、`purpose-red.log`、`readable-red.log` 和 `readable-scoped.log`。

共享工作台的 API、知识 Worker、DocReader 与编制 Worker 均已加载 Terra。上线前确认分析租约、在途请求、编制作业与知识队列为空。共享 Python 镜像沿用现场版本，叠加已提交的 `cead804` 中两个模型配置文件，以支持部署指定的大纲 `reasoning_effort=none`。共享模型的文本和随机读图探针均返回所求值。另从共享工作台提交一份模拟采购文件，提取、核验、格式目录和事项归属四次请求的模型回执均为 `codex/gpt-6.1-terra`，大纲正常完成，探针项目已结束。上线前后镜像、健康检查及逐请求回执见上级目录的 `shared-terra/deployed.json` 和 `shared-terra/workbench-check.json`。

#### P0 共享工作台发布复验

共享开发栈的 API、知识 Worker、DocReader 和 Python 招标进程加载 P0 源码 `0924ea5` 构建的镜像，Compose 配置为 `f5bf9ae`。既有迁移校验通过，`/ready` 返回正常。Rust OCR 取用 Terra 的已确认读图能力。编辑验证使用现有 ONLYOFFICE 签名密钥，API 使用独立的会话能力密钥。镜像、配置与验收回执位于 `/opt/workspace/kb-tender-evidence/knowledge-p0-release-gYnYmchB/`。

| 核验 | 共享工作台结果 | 回执与成品 |
| --- | --- | --- |
| 选版与成稿 | 同一份大纲修订选用 KB-X200 Rev 1.0 或 Rev 2.0。两稿分别采用 55 dB 和 65 dB，均回查手册物理第 2 页第 1 表第 2 行，保留缺失工况。旧版为非当前版，明确选版后可使用。 | `shared/acceptance-summary.json` |
| 扫描件与保存 | 无文字层的资质扫描件经知识 Worker 识别并发布。两稿附扫描件及无效声明，已在 ONLYOFFICE 编辑保存、重开并按版本导出 PDF。从两份 PDF 第 3 页证照区域读出证号 SIM-QUAL-2026-017 和有效期 2028-06-30。 | `shared/sample/edited-old.docx`、`shared/sample/edited-new.docx`、`shared/editor-old.json`、`shared/editor-new.json` |
| 正式举证与原件读取失败 | 要求有效资质的对照将无效样件留在待补。模拟独立样件原件读取失败后，正文保留有依据的证号和有效期，附件待补，覆盖为部分支持。故障对照恢复后已核对原件摘要。 | `shared/primary/verified-old.json`、`shared/unreadable-result.json` |

最终候选通过全栈预检、508 项 Rust 测试及 6 组隔离 PostgreSQL 用例、3178 项 Python 单测与 wire fixture、367 项工作流与验收、152 项 Chromium E2E。部署配置另通过 12 项离线测试，回执见 `verification.json`。

两个模拟项目已结束。正式举证对照保留“采购一台”的分析遗漏及其人工确认记录。正式投标的 L3 验收使用实际项目及企业原件。[验收标准](acceptance.md)

#### P1 模拟召回评测

隔离栈运行共享工作台的 `0924ea5` 镜像。9 条文档记录由真实 Worker 从 8 份不同的模拟 PDF 建索引。检索入口使用固定产品与版本、短期任务凭据和隔离授权记录。正常集有 24 题，其中 17 题有可定位的原文，7 题无适用证据。另做服务故障、越权选版和短查询对照。证据、语料及逐题结果位于 `/opt/workspace/kb-tender-evidence/knowledge-p1-eval-1s9HK4XW/`。

| 方法 | 首条命中 | 前三条命中 | 前三条覆盖全部标注原文 | 采用判断正确 | 错误采用 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 现有 assembly_pg | 12/17 | 17/17 | 17/17 | 23/24 | 1 |
| 精确查找 | 7/17 | 13/17 | 13/17 | 20/24 | 0 |
| RRF | 12/17 | 17/17 | 17/17 | 23/24 | 1 |
| RRF + 精确 | 15/17 | 15/17 | 15/17 | 22/24 | 0 |
| RRF + 精确 + 上下文 | 16/17 | 16/17 | 16/17 | 23/24 | 0 |
| RRF + 精确 + Terra 重排 | 17/17 | 17/17 | 17/17 | 23/24 | 1 |

命中核对同版原件摘要、发布代次与 Markdown 字节区间，表格核对物理行，证照核对扫描图绑定及原件。采用判断由固定 Terra 提示盲选前三候选，再用标注核对所选证据、事实、条件及附件。本组评测选择留用当前 `assembly_pg` 默认值。

- **关键词召回。** 完整题目产生 0 个词面命中，RRF 的命中指标与现有检索相同。7 条短查询有 6 条得到词面命中，分数均低于现有 0.3 门槛。短查询诊断中若接纳正分关键词，首条命中由 4/7 变为 7/7。关键词专用版本的明确查询也受该门槛影响。短词结果供后续限定范围的阈值实验使用。
- **精确匹配和上下文。** 精确匹配使用型号、证号和归一的数值单位，与 RRF 合用后首条命中增加 3 题，前三条少 2 题。带父块和邻块的版本找回了电源输入值，海拔表行仍在前三条之外。手册明写工作海拔 2500 米及超过 1800 米时的例外，未声明工作海拔的上限。将记载值提升为上限属于错误采用。
- **重排与成本。** 现有入口三轮共 72 次，P50 1.84 秒，P95 4.64 秒。每轮有 23 个查询走真实向量模型。Terra 对固定候选重排 4 批，首条和前三条均为 17/17，单批 P50 3.88 秒，仍有 1 题把海拔上限判为完整支持。最终盲选 11 批。首轮盲选的原件规则误用于普通参数，校正后用同一候选重跑。两轮盲选加重排共 26 次 Terra 请求，回执合计 261073 Token。
- **失败边界。** 关键词空结果收到一次 HTTP 200，产生 `knowledge_no_hits`。隔离向量服务故障收到四次 HTTP 503，产生 `knowledge_unavailable`。未选新版返回 HTTP 404。7 道无适用证据题均在校正后的盲选中留空。

各方法的开发对照均使用同一批资料。真实编制的保存版 Word 与 PDF 验证见 [P0 共享工作台发布复验](#p0-共享工作台发布复验)。P1 回执见 `metrics.json`、`scored-cases.csv`、`lexical-diagnostics.json`、`fault-and-scope.json` 和 `verification.json`。
