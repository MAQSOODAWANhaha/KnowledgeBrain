import { Badge } from "@astryxdesign/core/Badge";
import { Banner } from "@astryxdesign/core/Banner";
import { Button } from "@astryxdesign/core/Button";
import { Card } from "@astryxdesign/core/Card";
import { CheckboxInput } from "@astryxdesign/core/CheckboxInput";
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
import { useCallback, useEffect, useState } from "react";
import { type FaqEntry, api } from "../api";

function parseCitations(raw: string): string[] {
  return raw
    .split(/[\n,，]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function errorText(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

type FaqDraft = { mode: "create" | "edit"; entry?: FaqEntry };

function FaqEditorDialog({
  draft,
  productId,
  versionId,
  onClose,
  onSaved,
}: {
  draft: FaqDraft | null;
  productId: string;
  versionId: string;
  onClose: () => void;
  onSaved: () => Promise<void>;
}) {
  const showToast = useToast();
  const entry = draft?.entry;
  const [question, setQuestion] = useState(entry?.question ?? "");
  const [answer, setAnswer] = useState(entry?.answer ?? "");
  const [citationsText, setCitationsText] = useState(
    entry?.standard_citations.join("\n") ?? "",
  );
  const [enabled, setEnabled] = useState(entry?.enabled ?? true);
  const [saving, setSaving] = useState(false);
  const [formErr, setFormErr] = useState("");

  function close() {
    if (!saving) onClose();
  }

  async function submit() {
    if (!draft || saving) return;
    const q = question.trim();
    const a = answer.trim();
    if (!q || !a) {
      setFormErr("问题与标准答案均不能为空。");
      return;
    }
    setSaving(true);
    setFormErr("");
    try {
      const standard_citations = parseCitations(citationsText);
      if (draft.mode === "create") {
        await api.createFaq(productId, versionId, {
          question: q,
          answer: a,
          standard_citations,
        });
        showToast({ type: "info", body: "FAQ 条目已建立并加入本版本检索索引。" });
      } else if (draft.entry) {
        await api.updateFaq(productId, versionId, draft.entry.id, {
          question: q,
          answer: a,
          standard_citations,
          enabled,
        });
        showToast({ type: "info", body: "FAQ 条目已更新并局部刷新索引。" });
      }
      onClose();
      await onSaved();
    } catch (e) {
      setFormErr(errorText(e, "保存 FAQ 失败"));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog
      isOpen={!!draft}
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <DialogHeader
        title={draft?.mode === "edit" ? "编辑 FAQ 条目" : "新建 FAQ 条目"}
        onOpenChange={(open) => {
          if (!open) close();
        }}
      />
      {draft && (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void submit();
          }}
        >
          <VStack gap={3}>
            {formErr && <Banner role="alert" status="error" title={formErr} />}
            <TextInput
              label="标准问题"
              placeholder="例如：应急响应现场到场 SLA 是多少？"
              value={question}
              isDisabled={saving}
              hasAutoFocus
              onChange={setQuestion}
            />
            <TextArea
              label="标准答复"
              rows={5}
              value={answer}
              isDisabled={saving}
              onChange={setAnswer}
            />
            <TextArea
              label="参考出处（可选，每行一条或逗号分隔）"
              rows={2}
              value={citationsText}
              isDisabled={saving}
              onChange={setCitationsText}
            />
            {draft.mode === "edit" && (
              <CheckboxInput
                label="启用实时检索"
                value={enabled}
                isDisabled={saving}
                onChange={setEnabled}
              />
            )}
            <HStack gap={2} hAlign="end">
              <Button
                type="button"
                variant="secondary"
                label="取消"
                isDisabled={saving}
                onClick={close}
              />
              <Button
                type="submit"
                variant="primary"
                label={saving ? "保存中…" : "保存"}
                isDisabled={saving || !question.trim() || !answer.trim()}
              />
            </HStack>
          </VStack>
        </form>
      )}
    </Dialog>
  );
}

export function VersionFaqPanel({
  productId,
  versionId,
  onCountChange,
}: {
  productId: string;
  versionId: string;
  onCountChange?: (count: number) => void;
}) {
  const showToast = useToast();
  const [items, setItems] = useState<FaqEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState("");
  const [editing, setEditing] = useState<FaqDraft | null>(null);
  const [editorSession, setEditorSession] = useState(0);

  const load = useCallback(async () => {
    setLoading(true);
    setErr("");
    try {
      const list = await api.faqs(productId, versionId);
      setItems(list);
      onCountChange?.(list.length);
    } catch (e) {
      setErr(errorText(e, "FAQ 列表读取失败"));
    } finally {
      setLoading(false);
    }
  }, [productId, versionId, onCountChange]);

  useEffect(() => {
    void load();
  }, [load]);

  function openDraft(draft: FaqDraft) {
    setEditorSession((session) => session + 1);
    setEditing(draft);
  }

  async function toggleEnabled(entry: FaqEntry) {
    try {
      await api.updateFaq(productId, versionId, entry.id, {
        enabled: !entry.enabled,
      });
      showToast({
        type: "info",
        body: entry.enabled ? "已停用该 FAQ（移出实时检索）" : "已启用该 FAQ",
      });
      await load();
    } catch (e) {
      showToast({
        type: "error",
        body: errorText(e, "状态更新失败"),
      });
    }
  }

  async function remove(entry: FaqEntry) {
    if (!window.confirm(`确认删除 FAQ「${entry.question}」？删除后将移出本版本实时检索。`)) {
      return;
    }
    try {
      await api.deleteFaq(productId, versionId, entry.id);
      showToast({ type: "info", body: "已删除 FAQ 条目。" });
      await load();
    } catch (e) {
      showToast({
        type: "error",
        body: errorText(e, "删除 FAQ 失败"),
      });
    }
  }

  return (
    <VStack gap={4}>
      <Card>
        <HStack gap={3} hAlign="between" vAlign="center" wrap="wrap">
          <VStack gap={1}>
            <Text weight="semibold">高频标准问答（FAQ）</Text>
            <Text type="supporting">
              FAQ 独立索引并参与产品问答与检索线索召回；投标正式举证仍回溯至原件正文、表行或已绑定原图。
            </Text>
          </VStack>
          <Button
            variant="primary"
            label="新建 FAQ"
            onClick={() => openDraft({ mode: "create" })}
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
            <Skeleton height={48} />
            <Skeleton height={48} />
          </VStack>
        </Card>
      ) : items.length === 0 ? (
        <Card>
          <EmptyState
            title="还没有 FAQ 条目"
            description="把高频标准口径沉淀为本版本 FAQ，更新或停用仅影响该条目自身索引。"
          />
        </Card>
      ) : (
        <Card padding={0}>
          <List hasDividers>
            {items.map((entry) => (
              <ListItem
                key={entry.id}
                label={
                  <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                    <HStack gap={2} vAlign="center" wrap="wrap">
                      <Text weight="semibold">{entry.question}</Text>
                      <Badge
                        variant={entry.enabled ? "success" : "neutral"}
                        label={entry.enabled ? "已启用" : "已停用"}
                      />
                    </HStack>
                    <HStack gap={1}>
                      <Button
                        size="sm"
                        variant="ghost"
                        label="编辑"
                        onClick={() => openDraft({ mode: "edit", entry })}
                      />
                      <Button
                        size="sm"
                        variant="ghost"
                        label={entry.enabled ? "停用" : "启用"}
                        onClick={() => void toggleEnabled(entry)}
                      />
                      <Button
                        size="sm"
                        variant="ghost"
                        label="删除"
                        onClick={() => void remove(entry)}
                      />
                    </HStack>
                  </HStack>
                }
                description={
                  <VStack gap={2}>
                    <Text display="block">{entry.answer}</Text>
                    {entry.standard_citations.length > 0 ? (
                      <HStack gap={1} wrap="wrap" vAlign="center">
                        <Text type="supporting">参考出处：</Text>
                        {entry.standard_citations.map((citation, index) => (
                          <Badge key={index} variant="info" label={citation} />
                        ))}
                      </HStack>
                    ) : null}
                  </VStack>
                }
              />
            ))}
          </List>
        </Card>
      )}

      <FaqEditorDialog
        key={editorSession}
        draft={editing}
        productId={productId}
        versionId={versionId}
        onClose={() => setEditing(null)}
        onSaved={load}
      />
    </VStack>
  );
}
