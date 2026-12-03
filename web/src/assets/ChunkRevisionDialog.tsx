import { Badge } from "@astryxdesign/core/Badge";
import { Banner } from "@astryxdesign/core/Banner";
import { Button } from "@astryxdesign/core/Button";
import { Card } from "@astryxdesign/core/Card";
import { Dialog, DialogHeader } from "@astryxdesign/core/Dialog";
import { EmptyState } from "@astryxdesign/core/EmptyState";
import { HStack } from "@astryxdesign/core/HStack";
import { List, ListItem } from "@astryxdesign/core/List";
import { Skeleton } from "@astryxdesign/core/Skeleton";
import { Text } from "@astryxdesign/core/Text";
import { TextArea } from "@astryxdesign/core/TextArea";
import { TextInput } from "@astryxdesign/core/TextInput";
import { useToast } from "@astryxdesign/core/Toast";
import { VStack } from "@astryxdesign/core/VStack";
import { useEffect, useState } from "react";
import {
  type ChunkRevisionHistory,
  type DocChunk,
  api,
} from "../api";

export type ChunkRevisionTarget = {
  chunk: DocChunk;
  label: string;
  mode: "edit" | "history";
};

const refreshBadge: Record<
  string,
  { label: string; variant: "success" | "error" | "warning" | "neutral" }
> = {
  refreshed: { label: "索引已刷新", variant: "success" },
  failed: { label: "索引刷新失败", variant: "error" },
  pending: { label: "待刷新索引", variant: "warning" },
};

function formatTime(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString("zh-CN", { hour12: false });
}

function RevisionEditor({
  content,
  reason,
  saving,
  unchanged,
  onContent,
  onReason,
  onCancel,
  onSubmit,
}: {
  content: string;
  reason: string;
  saving: boolean;
  unchanged: boolean;
  onContent: (value: string) => void;
  onReason: (value: string) => void;
  onCancel: () => void;
  onSubmit: () => void;
}) {
  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        onSubmit();
      }}
    >
      <VStack gap={3}>
        <TextArea
          label="修订后内容"
          rows={8}
          value={content}
          isDisabled={saving}
          onChange={onContent}
        />
        <TextInput
          label="修订说明（可选）"
          placeholder="例如：修正 OCR 证书编号或单位识别误差"
          value={reason}
          isDisabled={saving}
          onChange={onReason}
        />
        <HStack gap={2} hAlign="end">
          <Button
            type="button"
            variant="secondary"
            label="取消"
            isDisabled={saving}
            onClick={onCancel}
          />
          <Button
            type="submit"
            variant="primary"
            label={saving ? "刷新索引中…" : "保存并局部刷新索引"}
            isDisabled={saving || unchanged}
          />
        </HStack>
      </VStack>
    </form>
  );
}

function RevisionHistory({
  history,
  onClose,
  onContinue,
}: {
  history: ChunkRevisionHistory;
  onClose: () => void;
  onContinue: () => void;
}) {
  return (
    <VStack gap={3}>
      <Card>
        <VStack gap={1}>
          <HStack gap={2} vAlign="center">
            <Badge variant="neutral" label="原始底稿（不可变）" />
          </HStack>
          <Text display="block">{history.original_content}</Text>
        </VStack>
      </Card>
      {history.revisions.length === 0 ? (
        <Card>
          <EmptyState
            isCompact
            title="尚未人工修订"
            description="当前内容与解析原稿一致。"
          />
        </Card>
      ) : (
        <Card padding={0}>
          <List hasDividers>
            {[...history.revisions].reverse().map((rev) => {
              const status = refreshBadge[rev.index_refresh_status] ?? {
                label: rev.index_refresh_status,
                variant: "neutral" as const,
              };
              return (
                <ListItem
                  key={rev.id}
                  label={
                    <HStack gap={2} vAlign="center" wrap="wrap">
                      <Text weight="semibold">第 {rev.revision_no} 版</Text>
                      <Badge variant={status.variant} label={status.label} />
                      <Text type="supporting" hasTabularNumbers>
                        {formatTime(rev.created_at)}
                      </Text>
                    </HStack>
                  }
                  description={
                    <VStack gap={1}>
                      {rev.reason ? (
                        <Text type="supporting">理由：{rev.reason}</Text>
                      ) : null}
                      <Text display="block">{rev.revised_content}</Text>
                      {rev.refresh_error ? (
                        <Text type="supporting">刷新失败原因：{rev.refresh_error}</Text>
                      ) : null}
                    </VStack>
                  }
                />
              );
            })}
          </List>
        </Card>
      )}
      <HStack gap={2} hAlign="end">
        <Button variant="secondary" label="关闭" onClick={onClose} />
        <Button variant="primary" label="继续修订" onClick={onContinue} />
      </HStack>
    </VStack>
  );
}

export function ChunkRevisionDialog({
  docId,
  target,
  onClose,
  onRevised,
}: {
  docId: string;
  target: ChunkRevisionTarget | null;
  onClose: () => void;
  onRevised: (chunkId: string, nextContent: string) => void;
}) {
  const showToast = useToast();
  const [mode, setMode] = useState<"edit" | "history">("edit");
  const [content, setContent] = useState("");
  const [reason, setReason] = useState("");
  const [saving, setSaving] = useState(false);
  const [err, setErr] = useState("");
  const [history, setHistory] = useState<ChunkRevisionHistory | null>(null);
  const [loadingHistory, setLoadingHistory] = useState(false);

  const chunkId = target?.chunk.id ?? "";

  useEffect(() => {
    if (!target) return;
    setMode(target.mode);
    setContent(target.chunk.content);
    setReason("");
    setErr("");
    setHistory(null);
  }, [target]);

  useEffect(() => {
    if (!target || mode !== "history") return;
    let dead = false;
    setLoadingHistory(true);
    setErr("");
    api
      .chunkRevisions(docId, chunkId)
      .then((res) => {
        if (!dead) setHistory(res);
      })
      .catch((e) => {
        if (!dead) setErr(e instanceof Error ? e.message : "修订历史读取失败");
      })
      .finally(() => {
        if (!dead) setLoadingHistory(false);
      });
    return () => {
      dead = true;
    };
  }, [docId, chunkId, mode, target]);

  async function submitEdit() {
    if (!target || saving) return;
    const trimmed = content.trim();
    if (!trimmed) {
      setErr("修订后的块内容不能为空。");
      return;
    }
    if (trimmed === target.chunk.content.trim()) {
      setErr("修订内容与当前内容一致，请修改后再提交。");
      return;
    }
    setSaving(true);
    setErr("");
    try {
      const res = await api.reviseChunk(docId, target.chunk.id, {
        content: trimmed,
        reason: reason.trim(),
      });
      if (res.revision.index_refresh_status === "failed") {
        setErr(
          `修订记录已留档，但局部索引刷新失败（原检索内容未覆盖）：${res.revision.refresh_error || "索引服务异常"}`,
        );
        return;
      }
      onRevised(target.chunk.id, res.current_content);
      showToast({
        type: "info",
        body: `第 ${res.revision.revision_no} 次修订已生效，该块向量与全文索引已局部刷新。`,
      });
      onClose();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存修订失败");
    } finally {
      setSaving(false);
    }
  }

  const unchanged =
    !target || !content.trim() || content.trim() === target.chunk.content.trim();

  return (
    <Dialog
      isOpen={!!target}
      onOpenChange={(open) => {
        if (!open && !saving) onClose();
      }}
    >
      <DialogHeader
        title={
          target
            ? mode === "edit"
              ? `修订内容 · ${target.label}`
              : `修订历史 · ${target.label}`
            : "修订内容"
        }
        onOpenChange={(open) => {
          if (!open && !saving) onClose();
        }}
      />
      {target && (
        <VStack gap={4}>
          <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
            <HStack gap={2} vAlign="center">
              <Badge variant="neutral" label={target.chunk.chunk_type} />
              <Text type="supporting">
                仅局部重算该块向量与全文索引，不重跑整篇文档，不改写历史投标冻结件。
              </Text>
            </HStack>
            <HStack gap={2}>
              <Button
                size="sm"
                variant={mode === "edit" ? "primary" : "ghost"}
                label="编辑内容"
                isDisabled={saving}
                onClick={() => {
                  setErr("");
                  setMode("edit");
                }}
              />
              <Button
                size="sm"
                variant={mode === "history" ? "primary" : "ghost"}
                label="查看历史"
                isDisabled={saving}
                onClick={() => {
                  setErr("");
                  setMode("history");
                }}
              />
            </HStack>
          </HStack>

          {err && <Banner role="alert" status="error" title={err} />}

          {mode === "edit" ? (
            <RevisionEditor
              content={content}
              reason={reason}
              saving={saving}
              unchanged={unchanged}
              onContent={setContent}
              onReason={setReason}
              onCancel={onClose}
              onSubmit={() => void submitEdit()}
            />
          ) : loadingHistory ? (
            <VStack gap={2}>
              <Skeleton height={72} />
              <Skeleton height={120} />
            </VStack>
          ) : history ? (
            <RevisionHistory
              history={history}
              onClose={onClose}
              onContinue={() => setMode("edit")}
            />
          ) : null}
        </VStack>
      )}
    </Dialog>
  );
}
