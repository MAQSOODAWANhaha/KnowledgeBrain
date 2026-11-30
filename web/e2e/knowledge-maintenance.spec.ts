import { expect, test, type Page } from "@playwright/test";

const LINE_ID = "11111111-1111-1111-1111-111111111111";
const COMPANY_ID = "22222222-2222-2222-2222-222222222222";
const PROD_ID = "33333333-3333-3333-3333-333333333333";
const VER_ID = "44444444-4444-4444-4444-444444444444";
const DOC_ID = "55555555-5555-5555-5555-555555555555";
const OCR_CHUNK_ID = "66666666-6666-6666-6666-666666666666";
const TEXT_CHUNK_ID = "77777777-7777-7777-7777-777777777777";

async function authorize(page: Page) {
  await page.addInitScript(() => localStorage.setItem("kb.token", "p2-ui-test-token"));
}

function setupMockApi(page: Page) {
  let ocrContent = "证号：SIM-OCR-TYPO-001";
  const revisions: Array<Record<string, unknown>> = [];
  let faqs: Array<Record<string, unknown>> = [];
  const syncSources: Array<Record<string, unknown>> = [];
  let docs: Array<Record<string, unknown>> = [
    {
      id: DOC_ID,
      title: "星盾资质扫描件",
      file_name: "星盾资质扫描件.pdf",
      parse_status: "completed",
      index_ready: true,
      object_ref: "objects/" + "a".repeat(64),
    },
  ];

  return page.route("**/api/**", async (route) => {
    const req = route.request();
    const url = new URL(req.url());
    const path = url.pathname;
    const method = req.method();

    if (path === "/api/v1/me") {
      return route.fulfill({ json: { id: "user-1", email: "admin@local" } });
    }
    if (path === "/api/v1/workspaces") {
      return route.fulfill({
        json: [
          { id: COMPANY_ID, name: "公司资料", slug: "company", kind: "company" },
          { id: LINE_ID, name: "网络安全产品线", slug: "secops", kind: "product_line" },
        ],
      });
    }
    if (path === `/api/v1/workspaces/${COMPANY_ID}/products`) {
      return route.fulfill({
        json: [{ id: "88888888-8888-8888-8888-888888888888", workspace_id: COMPANY_ID, kind: "library", name: "资质证照", slug: "certs", current_version_id: null }],
      });
    }
    if (path === `/api/v1/workspaces/${LINE_ID}/products`) {
      return route.fulfill({
        json: [{ id: PROD_ID, workspace_id: LINE_ID, kind: "product", name: "星盾平台 V4.0", slug: "xingdun", current_version_id: VER_ID }],
      });
    }
    if (path === `/api/v1/products/${PROD_ID}/versions`) {
      return route.fulfill({
        json: [{ id: VER_ID, product_id: PROD_ID, label: "V4.0-2026", status: "active", current: true }],
      });
    }
    if (path.endsWith("/versions")) {
      return route.fulfill({ json: [] });
    }
    if (path === `/api/v1/products/${PROD_ID}/versions/${VER_ID}/documents`) {
      return route.fulfill({ json: docs });
    }
    if (path === `/api/v1/documents/${DOC_ID}/content`) {
      return route.fulfill({
        json: {
          id: DOC_ID,
          title: "星盾资质扫描件",
          file_name: "星盾资质扫描件.pdf",
          object_ref: "objects/" + "a".repeat(64),
          file_hash: "a".repeat(64),
          parse_status: "completed",
          index_ready: true,
          attempt: 1,
          published_generation: 1,
          content_issue: null,
          error_message: "",
          description: "",
          markdown: "# 星盾资质扫描件",
          chunks: [
            {
              id: TEXT_CHUNK_ID,
              chunk_type: "text",
              content: "7x24小时安全监控响应 <= 15分钟",
              context_header: "",
              start_at: 0,
              end_at: 20,
              generated_questions: [],
            },
            {
              id: OCR_CHUNK_ID,
              chunk_type: "image_ocr",
              content: ocrContent,
              context_header: "objects/" + "b".repeat(64),
              start_at: 0,
              end_at: 20,
              generated_questions: [],
            },
          ],
        },
      });
    }
    if (path === `/api/v1/documents/${DOC_ID}/chunks/${OCR_CHUNK_ID}` && method === "PATCH") {
      const body = req.postDataJSON() as { content: string; reason?: string };
      const prev = ocrContent;
      ocrContent = body.content;
      const rev = {
        id: `rev-${revisions.length + 1}`,
        chunk_id: OCR_CHUNK_ID,
        document_id: DOC_ID,
        product_version_id: VER_ID,
        revision_no: revisions.length + 1,
        original_content: "证号：SIM-OCR-TYPO-001",
        previous_content: prev,
        revised_content: body.content,
        reason: body.reason ?? "",
        editor_user_id: "user-1",
        index_refresh_status: "refreshed",
        refresh_error: null,
        created_at: "2026-11-30T08:00:00Z",
      };
      revisions.push(rev);
      return route.fulfill({
        json: { chunk_id: OCR_CHUNK_ID, document_id: DOC_ID, current_content: ocrContent, revision: rev },
      });
    }
    if (path === `/api/v1/documents/${DOC_ID}/chunks/${OCR_CHUNK_ID}/revisions` && method === "GET") {
      return route.fulfill({
        json: {
          chunk_id: OCR_CHUNK_ID,
          document_id: DOC_ID,
          chunk_type: "image_ocr",
          original_content: "证号：SIM-OCR-TYPO-001",
          current_content: ocrContent,
          revisions,
        },
      });
    }
    if (path === `/api/v1/products/${PROD_ID}/versions/${VER_ID}/faqs`) {
      if (method === "GET") return route.fulfill({ json: faqs });
      if (method === "POST") {
        const body = req.postDataJSON() as { question: string; answer: string; standard_citations?: string[] };
        const entry = {
          id: `faq-${faqs.length + 1}`,
          product_version_id: VER_ID,
          document_id: "doc-faq-1",
          chunk_id: "chunk-faq-1",
          question: body.question,
          answer: body.answer,
          standard_citations: body.standard_citations ?? [],
          enabled: true,
          created_by: "user-1",
          created_at: "2026-11-30T08:00:00Z",
          updated_at: "2026-11-30T08:00:00Z",
        };
        faqs = [...faqs, entry];
        return route.fulfill({ status: 201, json: entry });
      }
    }
    if (path.startsWith(`/api/v1/products/${PROD_ID}/versions/${VER_ID}/faqs/`)) {
      const faqId = path.split("/").pop()!;
      if (method === "PATCH") {
        const body = req.postDataJSON() as Record<string, unknown>;
        faqs = faqs.map((f) => (f.id === faqId ? { ...f, ...body } : f));
        return route.fulfill({ json: faqs.find((f) => f.id === faqId) });
      }
      if (method === "DELETE") {
        faqs = faqs.filter((f) => f.id !== faqId);
        return route.fulfill({ status: 204 });
      }
    }
    if (path === `/api/v1/products/${PROD_ID}/versions/${VER_ID}/sync-sources`) {
      if (method === "GET") return route.fulfill({ json: syncSources });
      if (method === "POST") {
        const body = req.postDataJSON() as { source_key: string; display_name: string; delete_policy?: string };
        const src = {
          id: "sync-1",
          product_version_id: VER_ID,
          source_key: body.source_key,
          display_name: body.display_name,
          delete_policy: body.delete_policy || "disable",
          cursor: "",
          last_synced_at: null,
          created_at: "2026-11-30T08:00:00Z",
          updated_at: "2026-11-30T08:00:00Z",
        };
        syncSources.push(src);
        return route.fulfill({ status: 201, json: src });
      }
    }
    if (path === `/api/v1/products/${PROD_ID}/versions/${VER_ID}/sync-sources/sync-1/apply` && method === "POST") {
      const body = req.postDataJSON() as { cursor: string };
      syncSources[0] = { ...syncSources[0], cursor: body.cursor, last_synced_at: "2026-11-30T08:10:00Z" };
      docs = [
        ...docs,
        {
          id: "doc-synced-1",
          title: "增量同步 SLA",
          file_name: "sync-page-100.txt",
          parse_status: "completed",
          index_ready: true,
          object_ref: "objects/" + "c".repeat(64),
        },
      ];
      return route.fulfill({
        json: {
          source_id: "sync-1",
          source_key: "confluence-secops",
          cursor: body.cursor,
          delete_policy: "disable",
          created: 1,
          unchanged: 0,
          replaced: 0,
          deleted: 1,
          items: [
            {
              external_id: "page-100",
              action: "created",
              document_id: "doc-synced-1",
              previous_document_id: null,
              status: "active",
              visibility_reason: "active_source_item",
            },
            {
              external_id: "page-old",
              action: "deleted",
              document_id: "doc-old",
              previous_document_id: null,
              status: "deleted_disabled",
              visibility_reason: "source_deleted_disabled_from_live_search",
            },
          ],
        },
      });
    }
    if (path === "/api/v1/files") {
      return route.fulfill({ status: 200, contentType: "application/pdf", body: "%PDF-1.4\n" });
    }
    return route.fulfill({ status: 404, json: {} });
  });
}

test("文档详情支持 OCR 块人工修订、局部索引刷新反馈与原稿历史查看", async ({ page }) => {
  await authorize(page);
  await setupMockApi(page);

  await page.goto(`/#/products/${LINE_ID}/${PROD_ID}/${VER_ID}/${DOC_ID}`);
  await page.getByRole("navigation", { name: "文档视图" }).getByRole("button", { name: /图像/ }).click();
  await expect(page.getByText("证号：SIM-OCR-TYPO-001")).toBeVisible();

  await page.getByRole("button", { name: "修订" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("仅局部重算该块向量与全文索引");
  await dialog.getByLabel("修订后内容").fill("证号：SIM-OCR-FIXED-888");
  await dialog.getByLabel("修订说明（可选）").fill("修正证号 OCR 误差");
  await dialog.getByRole("button", { name: "保存并局部刷新索引" }).click();

  await expect(page.getByText("证号：SIM-OCR-FIXED-888")).toBeVisible();

  await page.getByRole("button", { name: "历史" }).click();
  const histDialog = page.getByRole("dialog");
  await expect(histDialog).toContainText("原始底稿（不可变）");
  await expect(histDialog).toContainText("证号：SIM-OCR-TYPO-001");
  await expect(histDialog).toContainText("第 1 版");
  await expect(histDialog).toContainText("索引已刷新");
  await expect(histDialog).toContainText("修正证号 OCR 误差");
});

test("版本页支持高频 FAQ 增改停用与外部增量同步及删除可见性回执", async ({ page }) => {
  await authorize(page);
  await setupMockApi(page);

  await page.goto(`/#/products/${LINE_ID}/${PROD_ID}/${VER_ID}`);
  const nav = page.getByRole("navigation", { name: "版本资产视图" });
  await expect(nav.getByRole("button", { name: /文件 1/ })).toBeVisible();

  // FAQ tab
  await nav.getByRole("button", { name: /^FAQ/ }).click();
  await page.getByRole("button", { name: "新建 FAQ" }).click();
  const faqDialog = page.getByRole("dialog");
  await faqDialog.getByLabel("标准问题").fill("应急响应到场时间？");
  await faqDialog.getByLabel("标准答复").fill("北京市内 2 小时内到场，远程 15 分钟响应。");
  await faqDialog.getByLabel("参考出处（可选，每行一条或逗号分隔）").fill("手册第1页");
  await faqDialog.getByRole("button", { name: "保存" }).click();

  const main = page.getByRole("main");
  await expect(main.getByText("应急响应到场时间？")).toBeVisible();
  await expect(main.getByText("已启用")).toBeVisible();
  await expect(main.getByText("手册第1页")).toBeVisible();

  await main.getByRole("button", { name: "停用" }).click();
  await expect(main.getByText("已停用")).toBeVisible();

  // Sync tab
  await nav.getByRole("button", { name: /^增量同步/ }).click();
  await page.getByRole("button", { name: "登记同步来源" }).click();
  const srcDialog = page.getByRole("dialog");
  await srcDialog.getByLabel("来源唯一标识（source_key）").fill("confluence-secops");
  await srcDialog.getByLabel("来源名称").fill("安全运维知识库");
  await srcDialog.getByRole("button", { name: "登记" }).click();

  await expect(page.getByText("安全运维知识库")).toBeVisible();
  await expect(page.getByText("停用并移出实时检索")).toBeVisible();

  await page.getByRole("button", { name: "执行增量批次" }).click();
  const batchDialog = page.getByRole("dialog");
  await batchDialog.getByLabel("外部 ID（external_id）").fill("page-100");
  await batchDialog.getByLabel("标题").fill("增量同步 SLA");
  await batchDialog.getByLabel("正文内容").fill("7x24 监控 SLA <= 15 分钟");
  await batchDialog.getByLabel("本次删除的外部 ID（可选，每行一个或逗号分隔）").fill("page-old");
  await batchDialog.getByRole("button", { name: "提交增量批次" }).click();

  await expect(page.getByText("最近一次增量同步回执")).toBeVisible();
  await expect(page.getByText("新增入库")).toBeVisible();
  await expect(page.getByText("外部来源已删除：文档已停用并移出实时检索，历史冻结件仍可复核")).toBeVisible();
  await expect(nav.getByRole("button", { name: /文件 2/ })).toBeVisible();
});
