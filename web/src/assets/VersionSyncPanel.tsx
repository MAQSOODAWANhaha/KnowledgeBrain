import { Badge } from "@astryxdesign/core/Badge";
import { Banner } from "@astryxdesign/core/Banner";
import { Button } from "@astryxdesign/core/Button";
import { Card } from "@astryxdesign/core/Card";
import { Code } from "@astryxdesign/core/Code";
import { Dialog, DialogHeader } from "@astryxdesign/core/Dialog";
import { EmptyState } from "@astryxdesign/core/EmptyState";
import { HStack } from "@astryxdesign/core/HStack";
import { List, ListItem } from "@astryxdesign/core/List";
import { Selector } from "@astryxdesign/core/Selector";
import { Skeleton } from "@astryxdesign/core/Skeleton";
import { Text } from "@astryxdesign/core/Text";
import { TextArea } from "@astryxdesign/core/TextArea";
import { TextInput } from "@astryxdesign/core/TextInput";
import { useToast } from "@astryxdesign/core/Toast";
import { VStack } from "@astryxdesign/core/VStack";
import { useCallback, useEffect, useState } from "react";
import {
  type SyncBatchReceipt,
  type SyncDeletePolicy,
  type SyncSource,
  type SyncUpsertItem,
  api,
} from "../api";

const deletePolicyMeta: Record<
  SyncDeletePolicy,
  { label: string; variant: "warning" | "error" | "info" }
> = {
  disable: { label: "停用并移出实时检索", variant: "warning" },
  soft_delete: { label: "软删除文档", variant: "error" },
  retain: { label: "保留原检索可见性", variant: "info" },
};

const actionMeta: Record<
  string,
  { label: string; variant: "success" | "neutral" | "info" | "warning" | "error" }
> = {
  created: { label: "新增入库", variant: "success" },
  unchanged: { label: "幂等跳过", variant: "neutral" },
  replaced: { label: "替换更新", variant: "info" },
  deleted: { label: "已按策略删除", variant: "warning" },
  not_found: { label: "未追踪条目", variant: "neutral" },
};

const visibilityReasonLabels: Record<string, string> = {
  active_source_item: "当前有效来源，参与实时检索",
  idempotent_replay_unchanged: "内容摘要未变，幂等重放不产生重复版本",
  replaced_previous_revision: "新内容已替换旧文档；旧文档已停用但保留不可变原件供历史投标复核",
  source_deleted_disabled_from_live_search: "外部来源已删除：文档已停用并移出实时检索，历史冻结件仍可复核",
  source_deleted_soft_deleted: "外部来源已删除：文档已软删除并移出目录与实时检索，历史冻结件仍可复核",
  source_deleted_retained_by_policy: "外部来源已删除：按保留策略继续留在实时检索中",
  external_id_not_tracked: "该外部标识尚未在本同步来源中登记",
};

function formatTime(iso: string | null): string {
  if (!iso) return "尚未同步";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString("zh-CN", { hour12: false });
}

function errorText(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

type DraftUpsert = SyncUpsertItem & { key: number };

function SyncReceiptCard({ receipt }: { receipt: SyncBatchReceipt }) {
  return (
    <Card>
      <VStack gap={3}>
        <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
          <HStack gap={2} vAlign="center" wrap="wrap">
            <Text weight="semibold">最近一次增量同步回执</Text>
            <Code>{receipt.source_key}</Code>
            <Badge variant="info" label={`游标 ${receipt.cursor || "—"}`} />
          </HStack>
          <Text type="supporting" hasTabularNumbers>
            新增 {receipt.created} · 幂等跳过 {receipt.unchanged} · 替换 {receipt.replaced} · 删除{" "}
            {receipt.deleted}
          </Text>
        </HStack>
        <List hasDividers>
          {receipt.items.map((item, idx) => {
            const act = actionMeta[item.action] ?? {
              label: item.action,
              variant: "neutral" as const,
            };
            return (
              <ListItem
                key={`${item.external_id}-${idx}`}
                label={
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Code>{item.external_id}</Code>
                    <Badge variant={act.variant} label={act.label} />
                  </HStack>
                }
                description={
                  <Text type="supporting">
                    {visibilityReasonLabels[item.visibility_reason] ?? item.visibility_reason}
                  </Text>
                }
              />
            );
          })}
        </List>
      </VStack>
    </Card>
  );
}

function CreateSourceDialog({
  open,
  productId,
  versionId,
  onClose,
  onCreated,
}: {
  open: boolean;
  productId: string;
  versionId: string;
  onClose: () => void;
  onCreated: () => Promise<void>;
}) {
  const showToast = useToast();
  const [sourceKey, setSourceKey] = useState("");
  const [displayName, setDisplayName] = useState("");
  const [deletePolicy, setDeletePolicy] = useState<SyncDeletePolicy>("disable");
  const [creating, setCreating] = useState(false);
  const [createErr, setCreateErr] = useState("");

  function close() {
    if (!creating) onClose();
  }

  async function submitCreate() {
    if (creating) return;
    if (!sourceKey.trim() || !displayName.trim()) {
      setCreateErr("来源标识与显示名称均不能为空。");
      return;
    }
    setCreating(true);
    setCreateErr("");
    try {
      await api.createSyncSource(productId, versionId, {
        source_key: sourceKey.trim(),
        display_name: displayName.trim(),
        delete_policy: deletePolicy,
      });
      showToast({ type: "info", body: "外部同步来源已登记。" });
      onClose();
      await onCreated();
    } catch (e) {
      setCreateErr(errorText(e, "登记同步来源失败"));
    } finally {
      setCreating(false);
    }
  }

  return (
    <Dialog
      isOpen={open}
      onOpenChange={(next) => {
        if (!next) close();
      }}
    >
      <DialogHeader
        title="登记外部同步来源"
        onOpenChange={(next) => {
          if (!next) close();
        }}
      />
      {open && (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void submitCreate();
          }}
        >
          <VStack gap={3}>
            {createErr && <Banner role="alert" status="error" title={createErr} />}
            <TextInput
              label="来源唯一标识（source_key）"
              placeholder="例如：confluence-secops"
              value={sourceKey}
              isDisabled={creating}
              hasAutoFocus
              onChange={setSourceKey}
            />
            <TextInput
              label="来源名称"
              placeholder="例如：安全运维知识库"
              value={displayName}
              isDisabled={creating}
              onChange={setDisplayName}
            />
            <Selector
              label="来源删除策略"
              value={deletePolicy}
              isDisabled={creating}
              onChange={(v) => setDeletePolicy(v as SyncDeletePolicy)}
              options={[
                { value: "disable", label: "停用并移出实时检索（推荐，保留历史审计）" },
                { value: "soft_delete", label: "软删除文档（移出目录与实时检索）" },
                { value: "retain", label: "保留原检索可见性（仅记录来源删除说明）" },
              ]}
            />
            <HStack gap={2} hAlign="end">
              <Button
                type="button"
                variant="secondary"
                label="取消"
                isDisabled={creating}
                onClick={close}
              />
              <Button
                type="submit"
                variant="primary"
                label={creating ? "保存中…" : "登记"}
                isDisabled={creating || !sourceKey.trim() || !displayName.trim()}
              />
            </HStack>
          </VStack>
        </form>
      )}
    </Dialog>
  );
}

function initialCursor(source: SyncSource): string {
  return source.cursor ? `${source.cursor}-next` : "cursor-001";
}

function SyncBatchDialog({
  source,
  productId,
  versionId,
  onClose,
  onApplied,
}: {
  source: SyncSource | null;
  productId: string;
  versionId: string;
  onClose: () => void;
  onApplied: (receipt: SyncBatchReceipt) => Promise<void>;
}) {
  const showToast = useToast();
  const [cursor, setCursor] = useState(() => (source ? initialCursor(source) : ""));
  const [upserts, setUpserts] = useState<DraftUpsert[]>([
    { key: 1, external_id: "", title: "", content: "" },
  ]);
  const [deletesText, setDeletesText] = useState("");
  const [applying, setApplying] = useState(false);
  const [applyErr, setApplyErr] = useState("");

  function close() {
    if (!applying) onClose();
  }

  function updateUpsert(key: number, patch: Partial<SyncUpsertItem>) {
    setUpserts((cur) => cur.map((item) => (item.key === key ? { ...item, ...patch } : item)));
  }

  function addUpsertRow() {
    setUpserts((cur) => [
      ...cur,
      {
        key: (cur[cur.length - 1]?.key ?? 0) + 1,
        external_id: "",
        title: "",
        content: "",
      },
    ]);
  }

  function removeUpsertRow(key: number) {
    setUpserts((cur) => cur.filter((item) => item.key !== key));
  }

  async function submitBatch() {
    if (!source || applying) return;
    const validUpserts = upserts
      .map(({ external_id, title, content }) => ({
        external_id: external_id.trim(),
        title: title.trim(),
        content: content.trim(),
      }))
      .filter((item) => item.external_id || item.title || item.content);

    for (const item of validUpserts) {
      if (!item.external_id || !item.title || !item.content) {
        setApplyErr("每条新增/更新记录均须填齐外部 ID、标题与正文内容。");
        return;
      }
    }
    const deletes = deletesText
      .split(/[\n,，]+/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (validUpserts.length === 0 && deletes.length === 0) {
      setApplyErr("请至少填写一条新增/更新记录，或一条待删除的外部 ID。");
      return;
    }

    setApplying(true);
    setApplyErr("");
    try {
      const res = await api.applySyncBatch(productId, versionId, source.id, {
        cursor: cursor.trim(),
        upserts: validUpserts,
        deletes,
      });
      showToast({
        type: "info",
        body: `同步完成：新增 ${res.created} · 跳过 ${res.unchanged} · 替换 ${res.replaced} · 删除 ${res.deleted}`,
      });
      onClose();
      await onApplied(res);
    } catch (e) {
      setApplyErr(errorText(e, "增量同步执行失败"));
    } finally {
      setApplying(false);
    }
  }

  return (
    <Dialog
      isOpen={!!source}
      onOpenChange={(next) => {
        if (!next) close();
      }}
    >
      <DialogHeader
        title={source ? `执行增量同步 · ${source.display_name}` : "执行增量同步"}
        onOpenChange={(next) => {
          if (!next) close();
        }}
      />
      {source && (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void submitBatch();
          }}
        >
          <VStack gap={3}>
            {applyErr && <Banner role="alert" status="error" title={applyErr} />}
            <TextInput
              label="增量游标（cursor）"
              placeholder="例如：cursor-2026-11-30"
              value={cursor}
              isDisabled={applying}
              onChange={setCursor}
            />
            <VStack gap={2}>
              <HStack gap={2} hAlign="between" vAlign="center">
                <Text weight="semibold">新增 / 替换条目</Text>
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  label="添加一条"
                  isDisabled={applying}
                  onClick={addUpsertRow}
                />
              </HStack>
              {upserts.map((row, index) => (
                <Card key={row.key}>
                  <VStack gap={2}>
                    <HStack gap={2} hAlign="between" vAlign="center">
                      <Text type="supporting">条目 #{index + 1}</Text>
                      {upserts.length > 1 && (
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          label="移除"
                          isDisabled={applying}
                          onClick={() => removeUpsertRow(row.key)}
                        />
                      )}
                    </HStack>
                    <TextInput
                      label="外部 ID（external_id）"
                      placeholder="例如：page-100"
                      value={row.external_id}
                      isDisabled={applying}
                      onChange={(v) => updateUpsert(row.key, { external_id: v })}
                    />
                    <TextInput
                      label="标题"
                      placeholder="例如：7×24 监控 SLA 规范"
                      value={row.title}
                      isDisabled={applying}
                      onChange={(v) => updateUpsert(row.key, { title: v })}
                    />
                    <TextArea
                      label="正文内容"
                      rows={3}
                      value={row.content}
                      isDisabled={applying}
                      onChange={(v) => updateUpsert(row.key, { content: v })}
                    />
                  </VStack>
                </Card>
              ))}
            </VStack>
            <TextArea
              label="本次删除的外部 ID（可选，每行一个或逗号分隔）"
              rows={2}
              value={deletesText}
              isDisabled={applying}
              onChange={setDeletesText}
            />
            <HStack gap={2} hAlign="end">
              <Button
                type="button"
                variant="secondary"
                label="取消"
                isDisabled={applying}
                onClick={close}
              />
              <Button
                type="submit"
                variant="primary"
                label={applying ? "同步中…" : "提交增量批次"}
                isDisabled={applying}
              />
            </HStack>
          </VStack>
        </form>
      )}
    </Dialog>
  );
}

export function VersionSyncPanel({
  productId,
  versionId,
  onCountChange,
  onDocsChanged,
}: {
  productId: string;
  versionId: string;
  onCountChange?: (count: number) => void;
  onDocsChanged?: () => void;
}) {
  const [sources, setSources] = useState<SyncSource[]>([]);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState("");
  const [showCreate, setShowCreate] = useState(false);
  const [createSession, setCreateSession] = useState(0);
  const [activeSource, setActiveSource] = useState<SyncSource | null>(null);
  const [batchSession, setBatchSession] = useState(0);
  const [receipt, setReceipt] = useState<SyncBatchReceipt | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setErr("");
    try {
      const list = await api.syncSources(productId, versionId);
      setSources(list);
      onCountChange?.(list.length);
    } catch (e) {
      setErr(errorText(e, "同步来源读取失败"));
    } finally {
      setLoading(false);
    }
  }, [productId, versionId, onCountChange]);

  useEffect(() => {
    void load();
  }, [load]);

  return (
    <VStack gap={4}>
      <Card>
        <HStack gap={3} hAlign="between" vAlign="center" wrap="wrap">
          <VStack gap={1}>
            <Text weight="semibold">外部来源增量同步</Text>
            <Text type="supporting">
              按来源标识与游标同步新增、替换与删除；相同内容重放幂等不产生重复版本，删除或替换后的新检索可见性可解释且不影响历史投标冻结件。
            </Text>
          </VStack>
          <Button
            variant="primary"
            label="登记同步来源"
            onClick={() => {
              setCreateSession((session) => session + 1);
              setShowCreate(true);
            }}
          />
        </HStack>
      </Card>

      {err && (
        <Banner
          role="alert"
          status="error"
          title={err}
          endContent={<Button size="sm" label="重试" onClick={() => void load()} />}
        />
      )}

      {loading ? (
        <Card>
          <VStack gap={2}>
            <Skeleton height={52} />
            <Skeleton height={52} />
          </VStack>
        </Card>
      ) : sources.length === 0 ? (
        <Card>
          <EmptyState
            title="还没有外部同步来源"
            description="当外部知识库频繁更新时，可在此登记来源标识与删除策略，按游标增量同步。"
          />
        </Card>
      ) : (
        <Card padding={0}>
          <List hasDividers>
            {sources.map((src) => {
              const policy = deletePolicyMeta[src.delete_policy] ?? deletePolicyMeta.disable;
              return (
                <ListItem
                  key={src.id}
                  label={
                    <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text weight="semibold">{src.display_name}</Text>
                        <Code>{src.source_key}</Code>
                        <Badge variant={policy.variant} label={policy.label} />
                      </HStack>
                      <Button
                        size="sm"
                        variant="secondary"
                        label="执行增量批次"
                        onClick={() => {
                          setBatchSession((session) => session + 1);
                          setActiveSource(src);
                        }}
                      />
                    </HStack>
                  }
                  description={
                    <HStack gap={3} wrap="wrap" vAlign="center">
                      <Text type="supporting">当前游标：{src.cursor ? src.cursor : "—"}</Text>
                      <Text type="supporting" hasTabularNumbers>
                        最近同步：{formatTime(src.last_synced_at)}
                      </Text>
                    </HStack>
                  }
                />
              );
            })}
          </List>
        </Card>
      )}

      {receipt && <SyncReceiptCard receipt={receipt} />}

      <CreateSourceDialog
        key={createSession}
        open={showCreate}
        productId={productId}
        versionId={versionId}
        onClose={() => setShowCreate(false)}
        onCreated={load}
      />
      <SyncBatchDialog
        key={batchSession}
        source={activeSource}
        productId={productId}
        versionId={versionId}
        onClose={() => setActiveSource(null)}
        onApplied={async (next) => {
          setReceipt(next);
          await load();
          if (next.created > 0 || next.replaced > 0 || next.deleted > 0) {
            onDocsChanged?.();
          }
        }}
      />
    </VStack>
  );
}
