import { Buffer } from "node:buffer";
import { expect, test } from "@playwright/test";
import { draft, fixture, path, project } from "./tender.fixture";

test("a project exposes files, source analysis, one Word editor and versioned delivery", async ({ page }) => {
  const f = await fixture(page);
  await page.goto("/#/");
  await page.getByTestId("new-bid").click();
  await page.getByTestId("bid-title").fill("编制工作台专项");
  await page.getByTestId("bid-create").click();
  await expect(page).toHaveURL(new RegExp(`/bids/${project}/files$`));
  const nav = page.getByRole("navigation", { name: "项目导航" });
  for (const name of ["项目资料", "招标解读", "标书编制", "交付文件"]) await expect(nav.getByRole("link", { name: new RegExp(`^${name}`) })).toBeVisible();
  await expect(page.getByRole("cell", { name: "合成招标.pdf" })).toBeVisible();
  await nav.getByRole("link", { name: /^招标解读/ }).click();
  await expect(page.getByRole("heading", { name: "招标解读" })).toBeVisible();
  await expect(page.getByRole("region", { name: "招标事项" }).getByRole("link", { name: "应提交实施安排。", exact: true })).toBeVisible();
  await nav.getByRole("link", { name: /^标书编制/ }).click();
  await expect(page.getByTestId("docx-editor")).toBeVisible();
  await expect(page.getByRole("complementary", { name: "文件与章节目录" })).toBeVisible();
  await nav.getByRole("link", { name: /^交付文件/ }).click();
  await expect(page.getByRole("button", { name: "下载 DOCX v1" })).toBeEnabled();
  expect(f.state.starts).toHaveLength(0);
});

test("project file upload sends only the file", async ({ page }) => {
  const f = await fixture(page);
  await page.goto(`/#/bids/${project}/files`);
  await expect(page.getByLabel("资料用途")).toHaveCount(0);
  await expect(page.getByLabel("文件角色")).toHaveCount(0);
  await expect(page.getByRole("columnheader", { name: "用途" })).toHaveCount(0);
  await page.locator('input[type="file"]').setInputFiles({ name: "合成企业证明.pdf", mimeType: "application/pdf", buffer: Buffer.from("synthetic tender source") });
  await expect(page.getByRole("cell", { name: "合成企业证明.pdf" })).toBeVisible();
  expect(f.state.uploads).toHaveLength(1);
  expect(f.state.uploads[0]).not.toContain('name="kind"');
  expect(f.state.uploads[0]).not.toContain('name="role"');
  expect(f.state.starts).toHaveLength(0);
});

test("reselecting an upload after a lost response and refresh reuses its request key", async ({ page }) => {
  await fixture(page);
  const keys: string[] = [];
  await page.route(`${path}/documents`, async route => {
    keys.push(route.request().headers()["idempotency-key"]);
    if (keys.length === 1) return route.abort("failed");
    return route.fallback();
  });
  await page.goto(`/#/bids/${project}/files`);
  const input = page.locator('input[type="file"]');
  const file = { name: "合成企业证明.pdf", mimeType: "application/pdf", buffer: Buffer.from("synthetic tender source") };
  await input.setInputFiles(file);
  await expect(page.getByText(/上传未全部确认/)).toBeVisible();
  await page.reload();
  await input.setInputFiles(file);
  await expect(page.getByRole("cell", { name: file.name })).toBeVisible();
  expect(keys).toEqual([keys[0], keys[0]]);
});

test("the file catalog stays visible and accepts source recovery during a workbench outage", async ({ page }) => {
  await page.setViewportSize({ width: 768, height: 900 });
  const f = await fixture(page);
  f.state.failRead = true;
  const document = f.view.documents[0];
  document.source_status = "failed";
  await page.route(`${path}/documents`, route => route.fulfill({ json: f.view.documents }));
  await page.route(`${path}/documents/${document.id}/source/retry`, async route => {
    expect(route.request().method()).toBe("POST");
    expect(route.request().postData()).toBeNull();
    document.source_status = "ready";
    await route.fulfill({ json: document });
  });
  await page.goto(`/#/bids/${project}/files`);
  const detail = page.getByRole("region", { name: "文件详情" });
  await expect(detail.getByText("交接失败", { exact: true })).toBeVisible();
  await detail.getByRole("button", { name: "重试交接" }).click();
  await expect(detail.getByText("已上传，执行时读取", { exact: true })).toBeVisible();
  await expect(detail.getByRole("button", { name: "重试交接" })).toHaveCount(0);
  await expect(page.getByRole("cell", { name: document.file_name })).toHaveCount(1);
});

test("workbench polls the saved stamp and imports the first generated Word only on request", async ({ page }) => {
  await page.clock.install();
  const f = await fixture(page);
  const candidate = draft();
  f.view.current_docx = null;
  f.view.versions = [];
  f.view.generated_docx = { execution_id: candidate.execution_id!, sha256: candidate.sha256 };
  f.view.stamp = "first-state";
  const imports: unknown[] = [];
  const stamps: string[] = [];
  await page.route(url => url.pathname === `${path}/workbench` && url.searchParams.has("stamp"), async route => {
    const stamp = new URL(route.request().url()).searchParams.get("stamp")!;
    stamps.push(stamp);
    await route.fulfill({ json: { unchanged: true, stamp } });
  });
  await page.route(`${path}/executions/${candidate.execution_id}/word/import`, async route => {
    expect(route.request().method()).toBe("POST");
    imports.push(route.request().postDataJSON());
    delete f.view.generated_docx;
    f.view.current_docx = candidate;
    f.view.versions = [candidate];
    f.view.stamp = "saved-state";
    await route.fulfill({ json: candidate });
  });
  await page.goto(`/#/bids/${project}/authoring`);
  const importWord = page.getByRole("button", { name: "导入生成稿" });
  await expect(importWord).toBeVisible();
  await page.clock.runFor(5100);
  await expect.poll(() => stamps).toContain("first-state");
  expect(imports).toEqual([]);
  await importWord.click();
  await expect(importWord).toHaveCount(0);
  await expect(page.getByRole("button", { name: "正文已生成，查看Word" })).toBeVisible();
  expect(imports).toEqual([{ sha256: candidate.sha256 }]);
});
