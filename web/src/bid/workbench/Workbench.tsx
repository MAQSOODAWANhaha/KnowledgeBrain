import { List, ListItem } from "@astryxdesign/core/List";
import { Item } from "@astryxdesign/core/Item";
import { Toolbar } from "@astryxdesign/core/Toolbar";
import { Link } from "@astryxdesign/core/Link";
import { Code } from "@astryxdesign/core/Code";
import { type ReactNode, useCallback, useEffect, useRef, useState } from "react";
import { ApiError, createMutationAttempt, type MutationAttempt } from "../../api";
import { PageHeader } from "../../shell/PageHeader";
import { projectPanel } from "../../shell/ProjectNav";
import { guardHashNavigation, parseBidRoute, useHash } from "../../hash";
import { Shell } from "../../Shell";
import { authoringHref, type AuthoringStep } from "../authoring/routes";
import { DocxEditor, type DocxEditorHandle } from "../authoring/DocxEditor";
import { OutlinePlanner } from "../authoring/OutlinePlanner";
import type { WordNavigationRequest, WordNavigationResult } from "../authoring/wordNavigation";
import { TENDER_INPUT_ACCEPT } from "../authoring/media";
import type { DocxCurrent, DocxIdentity } from "../api/docx";
import { downloadTenderFile, downloadTenderPdf, executionError, tenderApi, tenderDocxApi, type DocumentStart, type TenderChapter, type TenderDocxCurrent, type TenderDraft, type TenderDocument } from "../api/workbench";
import { Badge } from "@astryxdesign/core/Badge";
import { Banner } from "@astryxdesign/core/Banner";
import { Button } from "@astryxdesign/core/Button";
import { Card } from "@astryxdesign/core/Card";
import { Center } from "@astryxdesign/core/Center";
import { Drawer, DrawerHeader } from "@astryxdesign/core/Drawer";
import { EmptyState } from "@astryxdesign/core/EmptyState";
import { Heading } from "@astryxdesign/core/Heading";
import { HStack } from "@astryxdesign/core/HStack";
import { IconButton } from "@astryxdesign/core/IconButton";
import { Layout, LayoutContent, LayoutPanel } from "@astryxdesign/core/Layout";
import { MetadataList, MetadataListItem } from "@astryxdesign/core/MetadataList";
import { MoreMenu } from "@astryxdesign/core/MoreMenu";
import { Spinner } from "@astryxdesign/core/Spinner";
import { Tab, TabList } from "@astryxdesign/core/TabList";
import { Text } from "@astryxdesign/core/Text";
import { VStack } from "@astryxdesign/core/VStack";
import { PanelLeftClose, PanelLeftOpen, PanelRightClose, PanelRightOpen } from "lucide-react";
import { FileInput } from "@astryxdesign/core/FileInput";
import { pixel, Table } from "@astryxdesign/core/Table";
import { GuideScreen } from "../../guide/GuideScreen";
import { AnalysisPane, analysisTabs, ChapterInspector, ChapterTree, flattenChapters, ItemDetail, itemKey, itemPlacements, type Placement } from "./WorkbenchPanels";
import { AnalysisReview } from "../AnalysisReview";
import { AnalysisRecovery } from "../AnalysisRecovery";
import { ChapterRevision } from "../authoring/ChapterRevision";
import { PendingQueue } from "../authoring/PendingQueue";
import { SavedWordReview } from "../authoring/SavedWordReview";
import { KnowledgeSelection, type KnowledgeSelection as KnowledgeChoice } from "../KnowledgeSelection";
import { analysisBadge, inProgress, executionStatus } from "../executionStatus";
import { ExecutionReport } from "../ExecutionReport";
import { useWorkbenchSnapshot } from "./useWorkbenchSnapshot";
import { TaskProgress } from "../TaskProgress";

const fileKind = (document: TenderDocument) => {
  const name = document.file_name.toLowerCase();
  if (document.media_type === "application/pdf" || name.endsWith(".pdf")) return "PDF";
  if (/wordprocessingml|msword/.test(document.media_type) || /\.docx?$/.test(name)) return "Word";
  if (/spreadsheetml|ms-excel|csv/.test(document.media_type) || /\.(xlsx?|csv)$/.test(name)) return "Excel";
  return name.split(".").pop()?.toUpperCase() ?? "文件";
};
const fileSize = (bytes: number) => bytes >= 1024 * 1024 ? `${(bytes / 1024 / 1024).toFixed(1)} MB` : `${Math.ceil(bytes / 1024)} KB`;
const canRetrySource = (document: TenderDocument) => document.source_status === "pending" || document.source_status === "failed";
function readStatus(document: TenderDocument) {
  if (document.source_status === "pending") return <Badge variant="warning" label="待交接" />;
  if (document.source_status === "failed") return <Badge variant="error" label="交接失败" />;
  return document.parse_status
    ? <Badge variant={/fail|error/.test(document.parse_status) ? "error" : /ready|complete|succeed/.test(document.parse_status) ? "success" : "neutral"} label={document.parse_status} />
    : <Badge variant="info" label="已上传，执行时读取" />;
}

function ProjectFiles({ documents, selectedId, onSelect }: { documents: TenderDocument[]; selectedId?: string; onSelect(id: string): void }) {
  return <Table hasHover idKey="id" data={documents} columns={[
    { key: "file_name", header: "文件", renderCell: (document) => <Link href={`#select-${document.id}`} aria-current={document.id === selectedId ? "true" : undefined}
      onClick={(event) => { event.preventDefault(); onSelect(document.id); }}>{document.file_name}</Link> },
    { key: "media_type", header: "类型", width: pixel(96), renderCell: (document) => <Badge variant="neutral" label={fileKind(document)} /> },
    { key: "byte_length", header: "大小", width: pixel(110), renderCell: (document) => <Text hasTabularNumbers>{fileSize(document.byte_length)}</Text> },
    { key: "parse_status", header: "处理状态", width: pixel(180), renderCell: readStatus },
  ]} />;
}

function FileDetail({ document, download, onRetry, busy }: {
  document: TenderDocument; download(url: string, name: string): Promise<void>; onRetry?: () => void; busy: boolean;
}) {
  const digest = document.sha256 ?? document.content_sha256;
  return <Card padding={0} role="region" aria-label="文件详情">
    <VStack gap={0}>
      <Toolbar label="文件详情标题" dividers={["bottom"]} startContent={<Text weight="semibold" maxLines={1}>{document.file_name}</Text>} />
      <VStack gap={3} padding={4}>
        <MetadataList label={{ width: 88 }}>
          <MetadataListItem label="类型">{fileKind(document)}</MetadataListItem>
          <MetadataListItem label="大小">{fileSize(document.byte_length)}</MetadataListItem>
          <MetadataListItem label="状态">{readStatus(document)}</MetadataListItem>
          {digest && <MetadataListItem label="指纹"><Code>{digest.slice(0, 16)}</Code></MetadataListItem>}
        </MetadataList>
        <HStack gap={2}>
          {document.download_url && <Button variant="secondary" label="下载原件" onClick={() => void download(document.download_url!, document.file_name)} />}
          {onRetry && <Button variant="secondary" label="重试交接" isDisabled={busy} onClick={onRetry} />}
        </HStack>
      </VStack>
    </VStack>
  </Card>;
}

function SavedPdfDownload({ projectId, version }: { projectId: string; version: TenderDraft }) {
  const [error, setError] = useState<string | null>(null);
  const request = useRef<AbortController | null>(null);
  useEffect(() => () => request.current?.abort(), []);
  async function download() {
    if (request.current) return;
    const controller = new AbortController();
    request.current = controller;
    setError(null);
    try { await downloadTenderPdf(projectId, version, controller.signal); }
    catch (ex) {
      if (!controller.signal.aborted) setError(ex instanceof Error ? ex.message : "PDF 下载失败，请重试。");
    } finally {
      controller.abort();
      request.current = null;
    }
  }
  return <>
    <Button size="sm" variant="ghost" label={`下载 PDF v${version.revision}`} clickAction={download} />
    {error && <Text role="alert" color="secondary">{error}</Text>}
  </>;
}

function SavedVersions({ projectId, latestRevision, currentId, busy, unsafe, ended, download, select }: {
  projectId: string; latestRevision: number | null; currentId?: string; busy: boolean; unsafe: boolean; ended: boolean;
  download(url: string, name: string): Promise<void>; select(version: TenderDraft): void;
}) {
  const [versions, setVersions] = useState<TenderDraft[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    setError(null);
    tenderApi.wordHistory(projectId, controller.signal).then(history => {
      if (!controller.signal.aborted) setVersions(history);
    }).catch(ex => {
      if (!controller.signal.aborted) setError(ex instanceof Error ? ex.message : "历史版本读取失败");
    });
    return () => controller.abort();
  }, [projectId, latestRevision, retry]);

  return <>
    {error && <Banner role="alert" status="error" title={error}
      endContent={<Button label="重试读取历史" size="sm" onClick={() => setRetry(value => value + 1)} />} />}
    {versions === null && !error && <Center minHeight={120}><Spinner label="正在读取历史版本" /></Center>}
    {versions?.length === 0 && !error && <EmptyState title="尚无已保存稿件。" description="在标书编制中生成正文后，已保存版本会列在这里。" />}
    {!!versions?.length && <Table data={versions} idKey="id" columns={[
      { key: "revision", header: "版本", width: pixel(150), renderCell: (version) => <HStack gap={2} vAlign="center"><Text weight="semibold">v{version.revision}</Text>{version.id === currentId && <Badge variant="info" label="当前稿" />}</HStack> },
      { key: "source", header: "来源", renderCell: (version) => version.source === "manual" ? "人工保存稿" : version.source === "recovered" ? "会话恢复稿（待核对）" : "编制生成稿" },
      { key: "download_url", header: "文件", renderCell: (version) => <HStack gap={2} wrap="wrap" vAlign="center">
        <Button size="sm" variant="ghost" label={`下载 DOCX v${version.revision}`} onClick={() => void download(version.download_url, `投标文件-v${version.revision}.docx`)} />
        <SavedPdfDownload projectId={projectId} version={version} />
        {version.id !== currentId && <Button size="sm" variant="ghost" label={`选为当前稿 v${version.revision}`} isDisabled={busy || unsafe || ended} onClick={() => select(version)} />}
      </HStack> },
    ]} />}
  </>;
}

type PendingAction = { kind: "analysis" | "authoring"; attempt: MutationAttempt; body?: DocumentStart | Record<string, never> };
type OpenRequest = { id: string; mode: "view" | "edit"; expected?: DocxIdentity };

export function Workbench({ email }: { email: string }) {
  const route = parseBidRoute(useHash());
  return route && <ProjectWorkbench key={route.projectId} email={email} projectId={route.projectId} step={route.step} />;
}

function ProjectWorkbench({ email, projectId, step }: { email: string; projectId: string; step: AuthoringStep }) {
  const { view, fileCatalog, error, reload, retryRead, invalidate } = useWorkbenchSnapshot(projectId, step);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [wordUnsafe, setWordUnsafe] = useState(false);
  const [outlineUnsafe, setOutlineUnsafe] = useState(false);
  const [analysisUnsafe, setAnalysisUnsafe] = useState(false);
  const [recoveryUnsafe, setRecoveryUnsafe] = useState(false);
  const [revisionUnsafe, setRevisionUnsafe] = useState(false);
  const [savedReviewUnsafe, setSavedReviewUnsafe] = useState(false);
  const [pendingQueueUnsafe, setPendingQueueUnsafe] = useState(false);
  const [pendingNotes, setPendingNotes] = useState<Record<string, string>>({});
  const pendingNotesDirty = Object.entries(pendingNotes).some(([gapId, draft]) => {
    const item = (view?.pending_queue ?? []).find(entry => entry.gap_id === gapId);
    return item !== undefined && draft !== item.note;
  });
  const unsafe = wordUnsafe || outlineUnsafe || analysisUnsafe || recoveryUnsafe || revisionUnsafe || savedReviewUnsafe || pendingQueueUnsafe || pendingNotesDirty;
  const knowledgeKey = `kb.tender-knowledge:${projectId}`;
  const [knowledgeSelections, setKnowledgeSelections] = useState<KnowledgeChoice[]>(() => {
    try { const value: unknown = JSON.parse(sessionStorage.getItem(knowledgeKey) ?? "[]"); return Array.isArray(value) ? value.filter(item => item && typeof item.product_id === "string" && typeof item.version_id === "string") : []; }
    catch { return []; }
  });
  const changeKnowledge = (value: KnowledgeChoice[]) => {
    try { sessionStorage.setItem(knowledgeKey, JSON.stringify(value)); setKnowledgeSelections(value); }
    catch { setNotice("无法保留参考资料选择，请检查浏览器存储后重试。"); }
  };
  const [authoringMode, setAuthoringMode] = useState<"guide" | "outline" | "body" | null>(null);
  const [bodyOpened, setBodyOpened] = useState(false);
  const [pinned, setPinned] = useState<TenderDocxCurrent | null>(null);
  const editorRef = useRef<DocxEditorHandle | null>(null);
  const [navigationRequest, setNavigationRequest] = useState<WordNavigationRequest>();
  const [navigationNotice, setNavigationNotice] = useState<string | null>(null);
  const [openRequest, setOpenRequest] = useState<OpenRequest | null>(null);
  useEffect(() => { if (step === "authoring" && authoringMode === "body" && openRequest) setBodyOpened(true); }, [step, authoringMode, openRequest]);
  const [tool, setTool] = useState<"revision" | "savedReview" | "pendingQueue" | "execution" | "regenerate" | null>(null);
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (step !== "authoring" || authoringMode !== "body") return;
      if (event.key !== "[" && event.key !== "]") return;
      const target = event.target;
      if (target instanceof HTMLElement && target.closest("input, textarea, select, [contenteditable=true]")) return;
      event.preventDefault();
      if (event.key === "[") setLeftClosed(value => !value);
      else setRightClosed(value => !value);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [step, authoringMode]);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [leftClosed, setLeftClosed] = useState(() => window.matchMedia("(max-width: 700px)").matches);
  const [rightClosed, setRightClosed] = useState(() => window.matchMedia("(max-width: 1200px)").matches);
  useEffect(() => {
    const narrow = window.matchMedia("(max-width: 700px)");
    const closeDirectory = () => { if (narrow.matches) setLeftClosed(true); };
    narrow.addEventListener("change", closeDirectory);
    return () => narrow.removeEventListener("change", closeDirectory);
  }, []);
  // Below 900px the analysis side panel stacks under the item list.
  const [stacked, setStacked] = useState(() => window.matchMedia("(max-width: 899px)").matches);
  useEffect(() => {
    const query = window.matchMedia("(max-width: 899px)");
    const update = () => setStacked(query.matches);
    query.addEventListener("change", update);
    return () => query.removeEventListener("change", update);
  }, []);
  const [dismissedDraft, setDismissedDraft] = useState<string | null>(null);
  const [uploading, setUploading] = useState<string[]>([]);
  const [selectedFileId, setSelectedFileId] = useState<string | null>(null);
  const [analysisKind, setAnalysisKind] = useState("");
  const [selectedItem, setSelectedItem] = useState<string | null>(null);
  const executionAttempts = useRef(new Map<string, MutationAttempt>());
  const actionKey = `kb.tender-action:${projectId}`;
  const [pending, setPending] = useState<PendingAction | null>(() => {
    try {
      const item = JSON.parse(sessionStorage.getItem(actionKey) ?? "null") as PendingAction | null;
      return item && ["analysis", "authoring"].includes(item.kind) && typeof item.attempt?.idempotencyKey === "string" ? item : null;
    } catch { return null; }
  });
  useEffect(() => {
    if (!view) return;
    setAuthoringMode(current => current ?? (view.current_docx ? "body" : "outline"));
    if (view.current_docx) {
      const draft = view.current_docx;
      setOpenRequest(current => current ?? { id: draft.id, mode: "view", expected: { version_id: draft.id, docx_sha256: draft.sha256 } });
    }
    setSelectedId(current => current ?? flattenChapters(view.current_docx?.outline?.chapters ?? view.outline?.chapters ?? [])[0]?.chapter_id ?? null);
  }, [view]);
  useEffect(() => {
    const hasPendingDirty = pendingQueueUnsafe || pendingNotesDirty;
    if (!outlineUnsafe && !analysisUnsafe && !recoveryUnsafe && !revisionUnsafe && !savedReviewUnsafe && !hasPendingDirty) return;
    const originalHash = window.location.hash;
    const warn = () => setNotice(
      analysisUnsafe || recoveryUnsafe
        ? "请先提交或放弃分析修改，再离开项目。"
        : revisionUnsafe || savedReviewUnsafe
          ? "请先提交或放弃复核修改，再离开项目。"
          : hasPendingDirty
            ? "请先提交或放弃待核备注修改，再离开项目。"
            : "请先保存并确认大纲调整，再离开项目。",
    );
    const unload = (event: BeforeUnloadEvent) => { event.preventDefault(); event.returnValue = ""; };
    const click = (event: MouseEvent) => {
      const anchor = event.target instanceof Element ? event.target.closest("a[href]") : null;
      if (anchor && parseBidRoute(new URL(anchor.getAttribute("href")!, window.location.href).hash.replace(/^#/, ""))?.projectId !== projectId) {
        event.preventDefault(); event.stopPropagation(); warn();
      }
    };
    const unguard = guardHashNavigation(() => {
      if (parseBidRoute(window.location.hash.replace(/^#/, ""))?.projectId === projectId) return true;
      history.replaceState(null, "", `${window.location.pathname}${window.location.search}${originalHash}`); warn(); return false;
    });
    window.addEventListener("beforeunload", unload); document.addEventListener("click", click, true);
    return () => { window.removeEventListener("beforeunload", unload); document.removeEventListener("click", click, true); unguard(); };
  }, [outlineUnsafe, analysisUnsafe, recoveryUnsafe, revisionUnsafe, savedReviewUnsafe, pendingQueueUnsafe, pendingNotesDirty, projectId, step]);
  const onCurrentChange = useCallback((current: DocxCurrent | null) => setPinned(current as TenderDocxCurrent | null), []);
  const onNavigationResult = useCallback((result: WordNavigationResult) => {
    setNavigationNotice(result.ok ? "已定位 Word 中的书签位置。" : result.reason ?? "位置需要重新关联，请在 Word 中核对。");
  }, []);
  const onSaved = useCallback((current: DocxCurrent) => {
    setOpenRequest(request => request && { ...request, expected: { version_id: current.version_id, docx_sha256: current.docx_sha256 } });
    void reload();
  }, [reload]);
  async function start(kind: PendingAction["kind"], body: DocumentStart | Record<string, never> = {}) {
    if (busy || view?.project.status === "ended" && !pending || pending && pending.kind !== kind) return false;
    const requestBody = kind === "authoring" && knowledgeSelections.length ? { ...body, knowledge_selections: knowledgeSelections } : body;
    const action = pending ?? { kind, attempt: createMutationAttempt(), body: requestBody };
    try { sessionStorage.setItem(actionKey, JSON.stringify(action)); }
    catch { setNotice("无法保存任务恢复信息，本次尚未发送。请检查浏览器存储后重试。"); return false; }
    invalidate(); setPending(action); setBusy(true); setNotice(null);
    try {
      await tenderApi.start(projectId, kind, action.attempt, action.body ?? {});
      sessionStorage.removeItem(actionKey); setPending(null); await reload();
      return true;
    } catch (ex) {
      if (ex instanceof ApiError && ex.status >= 400 && ex.status < 500 && ex.status !== 408 && ex.status !== 429) {
        sessionStorage.removeItem(actionKey); setPending(null); setNotice(ex.message);
      } else setNotice("任务提交结果尚未确认。请确认同一次请求，避免重复创建付费任务。");
      return false;
    } finally { setBusy(false); }
  }
  async function upload(files: File[]) {
    if (!files.length || busy || !view || error || view.project.status === "ended") return;
    invalidate(); setBusy(true); setNotice(null); setUploading(files.map(file => file.name));
    try {
      for (const file of files) {
        await tenderApi.upload(projectId, file);
        setUploading(current => current.filter(name => name !== file.name));
      }
    } catch (ex) { setNotice(`上传未全部确认，请核对文件列表。可重新选择尚未确认的文件继续上传。${ex instanceof Error ? ex.message : ""}`); }
    finally { await reload(); setBusy(false); setUploading([]); }
  }
  async function retrySource(id: string) {
    if (busy) return;
    invalidate(); setBusy(true); setNotice(null);
    try { await tenderApi.retryDocumentSource(projectId, id); }
    catch (ex) { setNotice(ex instanceof Error ? ex.message : "交接结果尚未确认，请重试。"); }
    finally { await reload(); setBusy(false); }
  }
  async function importGenerated() {
    if (busy || !view?.generated_docx || view.project.status === "ended") return;
    invalidate(); setBusy(true); setNotice(null);
    try {
      await tenderApi.importGenerated(projectId, view.generated_docx);
      await reload();
    } catch (ex) {
      setNotice(ex instanceof Error ? ex.message : "生成稿导入尚未确认，请重试。");
    } finally {
      setBusy(false);
    }
  }
  async function selectDraft(draft: TenderDraft) {
    if (busy || view?.project.status === "ended") return;
    if (unsafe) { setNotice("请先保存并确认当前修改，再查看另一份稿件。"); return; }
    invalidate(); setBusy(true); setNotice(null);
    try {
      if (editorRef.current && !await editorRef.current.close()) {
        setNotice("当前文档会话尚未安全关闭，请确认保存状态后重试。");
        return;
      }
      const identity = { version_id: draft.id, docx_sha256: draft.sha256 };
      await tenderApi.selectDraft(projectId, identity, createMutationAttempt());
      setOpenRequest({ id: createMutationAttempt().idempotencyKey, mode: "view", expected: identity });
      setDismissedDraft(null); await reload();
    } catch (ex) { setNotice(ex instanceof ApiError && ex.status === 409 ? "稿件尚未切换，请回到标书编制确认保存并关闭 Word 会话后重试。" : ex instanceof Error ? ex.message : "稿件切换失败，当前稿件保持不变。"); }
    finally { setBusy(false); }
  }
  async function download(url: string, name: string) {
    try { await downloadTenderFile(url, name); }
    catch (ex) { setNotice(ex instanceof Error ? ex.message : "下载失败，请重试。"); }
  }
  async function executionAction(execution: string, action: "resume" | "cancel") {
    if (busy || action === "resume" && view?.project.status === "ended") return;
    const key = `${execution}:${action}`;
    const attempt = executionAttempts.current.get(key) ?? createMutationAttempt();
    executionAttempts.current.set(key, attempt);
    invalidate(); setBusy(true); setNotice(null);
    try {
      await tenderApi.execution(projectId, execution, action, attempt);
      executionAttempts.current.delete(key); await reload();
    } catch (ex) { setNotice(ex instanceof Error ? ex.message : "操作结果尚未确认，请重试同一操作。"); }
    finally { setBusy(false); }
  }
  const displayedDraft = pinned ?? view?.current_docx;
  const chapters = displayedDraft ? displayedDraft.outline?.chapters ?? [] : view?.outline?.chapters ?? [];
  const selected = flattenChapters(chapters).find(chapter => chapter.chapter_id === selectedId) ?? chapters[0] ?? null;
  const draftId = pinned?.version_id ?? openRequest?.expected?.version_id;
  const savedReviewVersion = displayedDraft ? { version_id: "version_id" in displayedDraft ? displayedDraft.version_id : displayedDraft.id,
    docx_sha256: "docx_sha256" in displayedDraft ? displayedDraft.docx_sha256 : displayedDraft.sha256,
    revision: displayedDraft.revision } : null;
  const displayedSource = displayedDraft?.source
    ?? (view?.current_docx?.id === savedReviewVersion?.version_id ? view?.current_docx?.source : undefined);
  const contextMatches = !displayedDraft || !!displayedDraft.execution_id && displayedDraft.execution_id === view?.context_execution_id;
  const reviewGeneratedVersion = view?.context_word;
  const reviewSourceLabel = reviewGeneratedVersion ? `生成稿 v${reviewGeneratedVersion.revision}` : "当前稿对应的生成稿";
  const candidate = view?.word_candidates.find(version => version.id !== draftId && version.id !== dismissedDraft && version.revision > (pinned?.revision ?? view.current_docx?.revision ?? 0));
  const packageRevision = view?.artifacts?.package_word_revision;
  const coverageIdentity = view?.coverage?.applies_to;
  const contextWord = view?.context_word;
  const coverageVersion = contextWord && coverageIdentity && contextWord.source === "generated"
    && contextWord.id === coverageIdentity.version_id && contextWord.sha256 === coverageIdentity.docx_sha256
    && contextWord.execution_id === coverageIdentity.execution_id ? contextWord : null;
  const coverageMatches = !!coverageVersion && displayedSource === "generated"
    && savedReviewVersion?.version_id === coverageIdentity?.version_id
    && savedReviewVersion?.docx_sha256 === coverageIdentity?.docx_sha256
    && displayedDraft?.execution_id === coverageIdentity?.execution_id;
  const ended = view?.project.status === "ended";
  const filesView = fileCatalog ?? view;
  const sectionLabel = step === "files" ? "项目资料" : step === "analysis" ? "招标解读" : step === "authoring" ? "标书编制" : "交付文件";
  const locate = (bookmark?: string | null) => {
    if (!draftId) return;
    if (!bookmark) { setNavigationNotice("位置需要重新关联：该位置没有可用的稳定书签，请使用 Word 自带导航核对。"); return; }
    setNavigationNotice("正在定位 Word 中的书签位置…");
    setNavigationRequest({ id: createMutationAttempt().idempotencyKey, versionId: draftId, bookmark });
  };
  const pickChapter = (chapter: TenderChapter) => { setSelectedId(chapter.chapter_id); locate(chapter.bookmark); };
  const openReviewTool = (name: "revision" | "savedReview") => { setRightClosed(false); setTool(name); };
  const revisionReady = contextMatches && !!view?.context_execution_id && !!view?.outline;
  const reviewShortcuts = savedReviewVersion && <VStack gap={2} role="group" aria-label="稿件复核入口" paddingInline={3} paddingBlock={2}>
    <Item density="compact" descriptionLines={2} label={`当前保存稿：Word v${savedReviewVersion.revision}`} description="读取已保存正文，包含人工修改；进入后确认复核版本。"
      endContent={<Button size="sm" variant="secondary" label="打开保存稿复核" onClick={() => openReviewTool("savedReview")} />} />
    <Item density="compact" descriptionLines={2} label={`生成稿修订基准：${revisionReady ? reviewSourceLabel : "暂无可用生成基准"}`} description="新稿生成后由你选择载入。"
      endContent={<Button size="sm" variant="secondary" label="基于生成稿修订" isDisabled={!revisionReady} onClick={() => openReviewTool("revision")} />} />
  </VStack>;
  const bodyMode = step === "authoring" && authoringMode === "body";
  const toolItems = [
    ...(bodyMode ? [
      { label: "按章节定向复核与修订", onClick: () => openReviewTool("revision") },
      { label: "核对已保存的 Word 内容", onClick: () => openReviewTool("savedReview") },
      { type: "divider" as const },
    ] : []),
    { label: "编制待核队列", onClick: () => setTool("pendingQueue") },
    { label: "执行详情", onClick: () => setTool("execution") },
    { label: "直接生成整稿", onClick: () => setTool("regenerate") },
  ];
  const pageActions = view && <HStack gap={2} vAlign="center">
    <MoreMenu label="更多操作" variant="secondary" alignment="end" items={toolItems} />
    {step === "analysis" && <Button variant="primary" label={pending?.kind === "analysis" ? "确认同一次分析请求" : "分析招标文件"} isDisabled={busy || ended && pending?.kind !== "analysis" || inProgress(view.analysis?.status) && pending?.kind !== "analysis" || !!pending && pending.kind !== "analysis"} onClick={() => void start("analysis")} />}
    {step === "authoring" && <Button variant="primary" label="编排大纲" onClick={() => { setAuthoringMode("outline"); window.location.hash = `/bids/${projectId}/authoring`; }} />}
  </HStack>;
  const placements = view ? itemPlacements(view) : new Map<string, Placement>();
  const analysisItems = view?.analysis?.items ?? [];
  const focusedIndex = analysisItems.findIndex((item, index) => itemKey(item, index) === selectedItem);
  const focusedItem = analysisItems[focusedIndex >= 0 ? focusedIndex : 0];
  const itemDetail = focusedItem && <ItemDetail item={focusedItem} placement={placements.get(focusedItem.item_id ?? "")} />;
  const analysisTabList = step === "analysis" && analysisItems.length ? <TabList aria-label="事项类型" value={analysisKind} onChange={setAnalysisKind}>
    {analysisTabs(analysisItems).map(tab => <Tab key={tab.value || "all"} value={tab.value} label={`${tab.label} ${tab.count}`} />)}
  </TabList> : undefined;
  const authoringTabs = step === "authoring" ? <TabList role="tablist" value={authoringMode === "body" || authoringMode === "guide" ? authoringMode : "outline"} onChange={value => setAuthoringMode(value as "guide" | "outline" | "body")}>
    <Tab value="guide" label="材料引导" panelId="guide-panel" />
    <Tab value="outline" label="大纲编排" panelId="outline-planner-panel" />
    <Tab value="body" label="正文编辑" panelId="word-editor-panel" />
  </TabList> : undefined;
  const closeTool = (open: boolean) => { if (!open) setTool(null); };
  const authoringStatus = view?.authoring?.status;
  const authoringAttention = !!authoringStatus && (inProgress(authoringStatus) || authoringStatus === "failed" || authoringStatus === "blocked" || !!view?.authoring?.progress?.request_states.uncertain);
  const latestRevision = view?.latest_word_revision;
  const headerStatus = !view ? undefined
    : step === "analysis" ? (({ label, tone }) => <Badge variant={tone} label={label} />)(analysisBadge(view.analysis))
    : step === "authoring" ? (view.current_docx ? <Badge variant="success" label={`已保存 v${view.current_docx.revision}`} /> : <Badge variant="neutral" label="尚无稿件" />)
    : step === "export" ? (latestRevision ? <Badge variant="success" label={`最新 v${latestRevision}`} /> : <Badge variant="neutral" label="尚无稿件" />)
    : undefined;
  const headerMeta: Array<[string, ReactNode]> | undefined = step === "files"
    ? filesView ? [["原件", `${filesView.documents.length} 份`], ["合计", fileSize(filesView.documents.reduce((sum, document) => sum + document.byte_length, 0))]] : undefined
    : !view ? undefined
    : step === "analysis" ? (view.analysis ? [["来源版本", view.analysis.source_version], ["分析修订", view.analysis.domain_revision], ["招标事项", `${view.analysis.items?.length ?? 0} 条`]] : undefined)
    : step === "authoring" ? [["大纲章节", `${flattenChapters(view.outline?.chapters ?? []).length} 个`], ["待补资料", `${view.gaps.length} 条`], ["当前稿", view.current_docx ? `Word v${view.current_docx.revision}` : "—"]]
    : [["当前稿", view.current_docx ? `v${view.current_docx.revision}` : "—"]];
  const projectTitle = (step === "files" ? filesView : view)?.project.title ?? "投标项目";
  return <Shell root="bids" email={email} onBeforeLeave={() => !unsafe}
    header={<PageHeader crumbs={[{ label: "投标项目", href: "/" }, { label: projectTitle, href: authoringHref(projectId, "files") }, { label: sectionLabel }]}
      title={sectionLabel} status={headerStatus} meta={headerMeta} actions={pageActions} tabs={authoringTabs ?? analysisTabList} />}
    panel={projectPanel({ projectId, step, view })}>
    <VStack gap={0} height="100%" minHeight={0}>
      {(error || notice || !view || pending || candidate || view.generated_docx || step === "authoring" && (authoringMode === "outline" && !bodyOpened && view?.current_docx || authoringAttention)) && <VStack gap={2} paddingInline={6} paddingBlockStart={4}>
        {error && <Banner role="alert" status="error" title={`${step === "files" && fileCatalog ? "暂时无法读取完整工作台。" : view ? "暂时无法更新工作台，已读取内容保持可用。" : "工作台读取失败："}${error}`} endContent={<Button size="sm" label="重试" onClick={retryRead} />} />}
        {notice && <Banner role="alert" status="error" title={notice} endContent={<Button size="sm" label="关闭提示" onClick={() => setNotice(null)} />} />}
        {view?.generated_docx && !ended && <Banner role="status" status="info" title="生成稿可导入"
          endContent={<Button label="导入生成稿" isDisabled={busy} onClick={() => void importGenerated()} />} />}
        {!view && !error && <Center minHeight={240}><Spinner label="正在读取项目、稿件和任务…" /></Center>}
        {view && pending && <Banner role="status" status="warning" title="存在尚未确认的提交，请确认同一次请求。刷新页面不会自动创建新任务。" />}
        {view && candidate && <Banner role="status" status="info" title={`${candidate.source === "recovered" ? "发现会话恢复稿" : "新稿"} v${candidate.revision} ${candidate.source === "recovered" ? "待核对" : "已生成"}`} description="当前稿件及人工修改保留，查看新稿前请确认当前修改已经保存。"
          endContent={<HStack gap={2}><Button label="查看新稿" variant="primary" isDisabled={busy || unsafe || ended} onClick={() => void selectDraft(candidate)} /><Button label="继续当前稿" variant="secondary" onClick={() => setDismissedDraft(candidate.id)} /></HStack>} />}
        {view && step === "authoring" && authoringMode === "outline" && !bodyOpened && view.current_docx && <Banner role="status" status="success" title="正文已生成" description={`可查看已保存的 Word v${view.current_docx.revision}，当前大纲调整继续保留。`} endContent={<Button label="正文已生成，查看Word" onClick={() => setAuthoringMode("body")} />} />}
        {view && step === "authoring" && view.authoring && <TaskProgress label={view.authoring.operation === "outline" ? "大纲任务" : "正文任务"} status={view.authoring.status} progress={view.authoring.progress} />}
      </VStack>}
        {step === "files" && filesView && (() => {
          const { documents, project } = filesView;
          const selectedFile = documents.find(document => document.id === selectedFileId) ?? documents[0];
          const writable = !!view && !error && project.status !== "ended";
          const retryAllowed = project.status !== "ended" && (!error || !!fileCatalog);
          const main = <Card padding={0}><VStack gap={0}>
            <Toolbar label="项目文件" dividers={["bottom"]} startContent={<Text weight="semibold">项目文件</Text>} endContent={<Text type="supporting" hasTabularNumbers>共 {documents.length} 份</Text>} />
            {documents.length ? <ProjectFiles documents={documents} selectedId={selectedFile?.id} onSelect={setSelectedFileId} /> : <EmptyState isCompact title="尚未上传项目文件" description="上传招标文件后即可分析招标事项。" />}
            {writable && <VStack gap={2} padding={4}>
              <FileInput label="选择项目文件" isLabelHidden mode="dropzone" description="拖入招标文件、附件、补遗或澄清，或点击选择文件" isMultiple accept={TENDER_INPUT_ACCEPT} value={null} isDisabled={busy} isLoading={uploading.length > 0} onChange={(files) => { const list = Array.isArray(files) ? files : files ? [files] : []; if (list.length) void upload(list); }} />
              <Text type="supporting">招标文件、附件、补遗和澄清都放在这里。分析会自行读取结构和内容，新资料用于后续编制快照，已有稿件保留。</Text>
              {uploading.map(name => <Text key={name} role="status">正在上传：{name}</Text>)}
            </VStack>}
          </VStack></Card>;
          const side = <VStack gap={4} width={stacked ? undefined : 340}>
            {selectedFile && <FileDetail document={selectedFile} download={download} busy={busy}
              onRetry={retryAllowed && canRetrySource(selectedFile) ? () => void retrySource(selectedFile.id) : undefined} />}
            {view && <Card><KnowledgeSelection value={knowledgeSelections} onChange={changeKnowledge} disabled={!writable || busy || !!pending} /></Card>}
          </VStack>;
          return <VStack isScrollable height="100%" paddingInline={6} paddingBlock={4} role="region" aria-label="项目资料">
            {stacked ? <VStack gap={4}>{main}{side}</VStack> : <HStack gap={4} vAlign="start"><VStack style={{ flex: 1, minWidth: 0 }}>{main}</VStack>{side}</HStack>}
          </VStack>;
        })()}
      {view && <>
        <Panel isShown={step === "analysis"} fill>
          {stacked
            ? <VStack isScrollable height="100%" gap={4}><AnalysisPane analysis={view.analysis} placements={placements} kind={analysisKind} selected={selectedItem} onSelect={setSelectedItem} /><VStack padding={4} role="complementary" aria-label="分析处理"><VStack gap={4}>
              {itemDetail}
              <AnalysisReview projectId={projectId} disabled={!!ended} onChanged={reload} onUnsafeChange={setAnalysisUnsafe} />
              <AnalysisRecovery projectId={projectId} readOnly={!!ended} disabled={busy || !!pending} onChanged={reload} onUnsafeChange={setRecoveryUnsafe} />
            </VStack></VStack></VStack>
            : <Layout height="fill"
              content={<LayoutContent padding={0}><AnalysisPane analysis={view.analysis} placements={placements} kind={analysisKind} selected={selectedItem} onSelect={setSelectedItem} /></LayoutContent>}
              end={<LayoutPanel width={380} hasDivider label="分析处理" role="complementary" padding={4}><VStack gap={4}>
              {itemDetail}
              <AnalysisReview projectId={projectId} disabled={!!ended} onChanged={reload} onUnsafeChange={setAnalysisUnsafe} />
              <AnalysisRecovery projectId={projectId} readOnly={!!ended} disabled={busy || !!pending} onChanged={reload} onUnsafeChange={setRecoveryUnsafe} />
            </VStack></LayoutPanel>} />}
        </Panel>
        <Panel id="guide-panel" role="tabpanel" aria-label="材料引导" isShown={step === "authoring" && authoringMode === "guide"} fill isScrollable><GuideScreen /></Panel>
        <Panel id="outline-planner-panel" role="tabpanel" aria-label="大纲编排" isShown={step === "authoring" && authoringMode === "outline"} fill><OutlinePlanner projectId={projectId} items={analysisItems} disabled={!!ended} bodyBusy={busy || !!pending && (pending.kind !== "authoring" || !pending.body || !("outline_revision_id" in pending.body)) || inProgress(view.authoring?.status) && pending?.kind !== "authoring"} bodyPending={pending?.kind === "authoring" && !!pending.body && "outline_revision_id" in pending.body} onGenerateBody={body => void start("authoring", body)} onUnsafeChange={setOutlineUnsafe} onExecutionAction={executionAction} /></Panel>
        <Panel id="word-editor-panel" role="tabpanel" aria-label="正文编辑" isShown={bodyMode} fill>
          <Layout height="fill"
            start={leftClosed
              ? <LayoutPanel width={48} hasDivider label="文件与章节目录" role="complementary" padding={1}><IconButton variant="ghost" label="展开目录" icon={<PanelLeftOpen size={18} />} aria-expanded={false} onClick={() => setLeftClosed(false)} /></LayoutPanel>
              : <LayoutPanel width={264} hasDivider label="文件与章节目录" role="complementary" padding={0}>
                <Toolbar label="目录操作" size="sm" dividers={["bottom"]}
                  startContent={<HStack gap={2} vAlign="center"><Text weight="semibold">目录</Text><Text type="supporting">{displayedDraft ? `Word v${displayedDraft.revision}` : "编制大纲"}</Text></HStack>}
                  endContent={<IconButton variant="ghost" size="sm" label="收起目录" icon={<PanelLeftClose size={16} />} aria-expanded onClick={() => setLeftClosed(true)} />} />
                <VStack gap={2} padding={3}>
                  <ChapterTree chapters={chapters} selectedId={selected?.chapter_id ?? null} gaps={contextMatches ? view.gaps : []} onSelect={pickChapter} onLocate={locate} />
                  {!!displayedDraft?.outline?.missing_chapter_ids?.length && <Banner status="warning" title={`${displayedDraft.outline.missing_chapter_ids.length} 个原章节未能绑定已保存文件，相关要求与待补记录仍保留。`} />}
                </VStack>
              </LayoutPanel>}
            content={<VStack role="region" aria-label="Word 稿件工作区" height="100%" minHeight={0} gap={0} isScrollable>
              {(rightClosed || navigationNotice) && <VStack gap={2} padding={3}>
                {rightClosed && reviewShortcuts}
                {navigationNotice && <Text role="status" type="supporting">{navigationNotice}</Text>}
              </VStack>}
              {openRequest && bodyOpened
                ? <DocxEditor workspaceId={projectId} readOnly={!!ended} ownerIdentity={email} api={tenderDocxApi} controlRef={editorRef} openRequest={openRequest} navigationRequest={navigationRequest} onNavigationResult={onNavigationResult} onUnsafeChange={setWordUnsafe} onCurrentChange={onCurrentChange} onSaved={onSaved} />
                : <Card><EmptyState headingLevel={2} title="投标稿尚未形成" description="请在大纲编排中生成并保存结构，再按已保存修订生成正文。"
                  actions={<>{inProgress(view.authoring?.status) && <Text role="status">编制任务正在执行，当前尚无可打开的 Word 文件。</Text>}{executionError(view.authoring?.error) && <Text role="alert">{executionError(view.authoring?.error)}</Text>}</>} /></Card>}
            </VStack>}
            end={<LayoutPanel width={rightClosed ? 48 : 360} hasDivider label="要求、依据与待补" role="complementary" padding={rightClosed ? 1 : 0}>
                {rightClosed && <IconButton variant="ghost" label="展开核对栏" icon={<PanelRightOpen size={18} />} aria-expanded={false} onClick={() => setRightClosed(false)} />}
                <Panel isShown={!rightClosed}>
                  <Toolbar label="核对栏操作" size="sm" dividers={["bottom"]}
                    startContent={<HStack gap={2} vAlign="center"><Text weight="semibold">章节核对</Text><Text type="supporting" maxLines={1}>{selected?.title ?? ""}</Text></HStack>}
                    endContent={<IconButton variant="ghost" size="sm" label="收起核对栏" icon={<PanelRightClose size={16} />} aria-expanded onClick={() => setRightClosed(true)} />} />
                  {reviewShortcuts}
                  <Panel isShown={tool === "revision"} padding={3} gap={2}><HStack hAlign="between" vAlign="center"><Heading level={2}>按章节定向复核与修订</Heading><Button size="sm" variant="ghost" label="返回章节核对" onClick={() => setTool(null)} /></HStack>
                    <ChapterRevision
            source={revisionReady ? { execution_id: view.context_execution_id!, label: reviewSourceLabel, chapters: view.outline!.chapters } : null}
            disabled={!!ended && !(pending?.kind === "authoring" && !!pending.body?.review_request) || wordUnsafe || !!pending && !(pending.kind === "authoring" && !!pending.body?.review_request) || inProgress(view.authoring?.status) && !pending}
            busy={busy} pending={pending?.kind === "authoring" && !!pending.body?.review_request}
            pendingRequest={pending?.kind === "authoring" && pending.body?.previous_execution_id && pending.body.review_request ? { previous_execution_id: pending.body.previous_execution_id, review_request: pending.body.review_request } : null}
            manualWordRevision={displayedSource === "manual" || displayedSource === "recovered" ? displayedDraft?.revision : null}
            onSubmit={body => start("authoring", body)} onUnsafeChange={setRevisionUnsafe} />
                  </Panel>
                  <Panel isShown={tool === "savedReview"} padding={3} gap={2}><HStack hAlign="between" vAlign="center"><Heading level={2}>核对已保存的 Word 内容</Heading><Button size="sm" variant="ghost" label="返回章节核对" onClick={() => setTool(null)} /></HStack>
                    <SavedWordReview projectId={projectId} version={savedReviewVersion} readOnly={!!ended} disabled={wordUnsafe || busy} onUnsafeChange={setSavedReviewUnsafe} />
                  </Panel>
                  <Panel isShown={tool !== "revision" && tool !== "savedReview"}><ChapterInspector chapter={selected} view={view} draftId={draftId} contextMatches={contextMatches} onLocate={locate} onDownload={download} onOpenPendingQueue={() => setTool("pendingQueue")} /></Panel>
                </Panel>
              </LayoutPanel>} />
        </Panel>
        {step === "export" && <VStack gap={4} paddingInline={6} paddingBlock={4} isScrollable height="100%" role="region" aria-label="交付文件">
          <Card padding={0}><VStack gap={0}>
            <Toolbar label="已保存稿件" dividers={["bottom"]} startContent={<Text weight="semibold">已保存稿件</Text>}
              endContent={<VStack gap={0} hAlign="end">
                {displayedDraft && <Text type="supporting" data-testid="word-coverage">当前查看稿 v{displayedDraft.revision}：{coverageMatches ? view.coverage?.headline : "覆盖待核"}</Text>}
                {coverageVersion && view.coverage?.headline && <Text type="supporting" data-testid="generated-coverage">生成稿 v{coverageVersion.revision}的覆盖统计：{view.coverage.headline}</Text>}
              </VStack>} />
            <SavedVersions projectId={projectId} latestRevision={view.latest_word_revision} currentId={view.current_docx?.id}
              busy={busy} unsafe={unsafe} ended={!!ended} download={download} select={version => void selectDraft(version)} />
            <VStack padding={3}><Text type="supporting">下载明确版本的已保存稿件。资料待补及复核问题随稿保留，文件生成不代表内容全部满足要求。</Text></VStack>
          </VStack></Card>
          {view.artifacts?.package_url && <Card padding={3}><Item label="编制交付包"
            description={<VStack gap={0}><Text type="supporting">{packageRevision ? `交付包来源：生成稿 v${packageRevision}。` : "交付包来源：最近一次成功编制。"}</Text><Text type="supporting">交付包对应原编制产物，不包含后续人工修改；人工保存稿请按上方版本下载。</Text></VStack>}
            endContent={<Button variant="secondary" label="下载编制交付包（包含待补清单）" onClick={() => void download(view.artifacts!.package_url!, "投标文件及附件.zip")} />} /></Card>}
          {view.gaps.length > 0 && <Card padding={0}><VStack gap={0}>
            <Toolbar label="编制时的待补记录" dividers={["bottom"]} startContent={<HStack gap={2} vAlign="center"><Text weight="semibold">编制时的待补记录</Text><Badge variant="warning" label={String(view.gaps.length)} /></HStack>} />
            <List hasDividers>{view.gaps.map((gap, index) => <ListItem key={`${gap.code}:${index}`} label={gap.detail} />)}</List>
          </VStack></Card>}
        </VStack>}
        <Drawer isOpen={tool === "pendingQueue"} onOpenChange={closeTool} label="编制待核队列" width={560}>
          <DrawerHeader title="编制待核队列" onOpenChange={closeTool} />
          {tool === "pendingQueue" && (
            <PendingQueue
              projectId={projectId}
              executionId={view.context_execution_id ?? null}
              items={view.pending_queue ?? []}
              readOnly={!!ended}
              draftNotes={pendingNotes}
              onDraftNotesChange={setPendingNotes}
              onLocate={bookmark => { locate(bookmark); setTool(null); }}
              onUpdated={() => reload()}
              onUnsafeChange={setPendingQueueUnsafe}
            />
          )}
        </Drawer>
        <Drawer isOpen={tool === "execution"} onOpenChange={closeTool} label="执行详情" width={440}>
          <DrawerHeader title="执行详情" onOpenChange={closeTool} />
          <VStack gap={3}>
            <MetadataList><MetadataListItem label="分析">{executionStatus(view.analysis?.status)}</MetadataListItem><MetadataListItem label="编制">{executionStatus(view.authoring?.status)}</MetadataListItem></MetadataList>
            {view.authoring?.usage && <Text>已发送 {view.authoring.usage.sent_requests} 次，重试 {view.authoring.usage.retry_requests} 次，Token {view.authoring.usage.total_tokens}；未知用量 {view.authoring.usage.unknown_usage_requests} 次。</Text>}
            {executionError(view.authoring?.error) && <Banner status="error" title={executionError(view.authoring?.error)} />}
            {view.authoring && (inProgress(view.authoring.status)
              ? <HStack><Button label="取消本次编制" isDisabled={busy} onClick={() => void executionAction(view.authoring!.execution_id, "cancel")} /></HStack>
              : ["failed", "blocked"].includes(view.authoring.status) && <HStack><Button label="继续本次编制" isDisabled={busy || ended} onClick={() => void executionAction(view.authoring!.execution_id, "resume")} /></HStack>)}
            {view.authoring && tool === "execution" && <ExecutionReport projectId={projectId} executionId={view.authoring.execution_id} status={view.authoring.status} />}
          </VStack>
        </Drawer>
        <Drawer isOpen={tool === "regenerate"} onOpenChange={closeTool} label="直接生成整稿" width={440}>
          <DrawerHeader title="直接生成整稿" onOpenChange={closeTool} />
          <VStack gap={3}>
            <Text>此入口重新生成大纲和正文。需要沿用人工编排时，请在大纲编排中按已保存修订生成正文。</Text>
            <HStack><Button variant="primary" label={pending?.kind === "authoring" && !(pending.body && ("outline_revision_id" in pending.body || "review_request" in pending.body)) ? "确认同一次编制请求" : view.current_docx ? "生成新稿" : "生成投标稿"} isDisabled={busy || ended && pending?.kind !== "authoring" || inProgress(view.authoring?.status) && pending?.kind !== "authoring" || !!pending && (pending.kind !== "authoring" || !!pending.body && ("outline_revision_id" in pending.body || "review_request" in pending.body))} onClick={() => void start("authoring")} /></HStack>
          </VStack>
        </Drawer>
      </>}
    </VStack>
  </Shell>;
}

// Keeps an inactive view mounted (editor sessions, unsent input) while taking it out of layout and the accessibility tree.
function Panel({ isShown, fill, isScrollable, padding, gap = 0, children, ...rest }: {
  isShown: boolean; fill?: boolean; isScrollable?: boolean; padding?: 3; gap?: 0 | 2; children: ReactNode;
  id?: string; role?: string; "aria-label"?: string;
}) {
  return <VStack {...rest} gap={gap} padding={padding} isScrollable={isScrollable} minHeight={fill ? 0 : undefined}
    style={{ display: isShown ? undefined : "none", flex: fill ? 1 : undefined }}>{children}</VStack>;
}
