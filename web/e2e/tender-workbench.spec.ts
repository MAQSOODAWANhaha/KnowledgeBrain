import { expect, test } from "@playwright/test";
import { fixture, project, path, type WordTestWindow, openTool } from "./tender.fixture";

test("the Word workspace keeps project actions in view when navigating chapters", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const f = await fixture(page); await f.ready();
  await page.getByRole("complementary", { name: "文件与章节目录" }).getByRole("button", { name: /项目人员/ }).click();
  await expect(page.getByRole("button", { name: "编排大纲", exact: true })).toBeInViewport({ ratio: 1 });
  await expect(page.getByRole("navigation", { name: "项目导航" })).toBeInViewport({ ratio: 1 });
  const editor = page.locator(".docx-editor-frame");
  await editor.scrollIntoViewIfNeeded();
  await expect(editor).toBeInViewport({ ratio: 0.99 });
  const box = await editor.boundingBox();
  expect(box).toBeTruthy();
  expect(box!.height).toBeGreaterThanOrEqual(420);
  expect(box!.y + box!.height).toBeLessThanOrEqual(901);
});

test("unconfirmed analysis does not hide an existing Word draft or add a second body editor", async ({ page }) => {
  const f = await fixture(page); await f.ready();
  await expect(page.getByTestId("docx-editor")).toBeVisible();
  await expect(page.getByTestId("docx-save")).toHaveCount(0);
  await expect(page.getByTestId("docx-mode")).toHaveText("编辑 Word");
  await expect(page.getByRole("region", { name: "Word 稿件工作区" }).locator("textarea,[contenteditable=true]")).toHaveCount(0);
  await expect(page.getByRole("tab", { name: /Markdown|内容浏览/ })).toHaveCount(0);
  expect(await page.evaluate(() => (window as unknown as WordTestWindow).wordTest.modes)).toEqual(["view"]);
});

test("a candidate and chapter selection never remount the open Word document", async ({ page }) => {
  await page.clock.install(); const f = await fixture(page); await f.ready(); f.candidate();
  await page.clock.runFor(5100);
  await expect(page.getByRole("button", { name: "查看新稿", exact: true })).toBeVisible();
  const frame = page.locator('.docx-editor-frame > iframe[name="frameEditor"]');
  await expect(frame).toBeVisible();
  expect(await frame.getAttribute("id")).toBeNull();
  await page.getByRole("complementary", { name: "文件与章节目录" }).getByRole("button", { name: "项目人员" }).click();
  await expect.poll(() => page.evaluate(() => (window as unknown as WordTestWindow).wordTest.navigated.length)).toBe(1);
  expect(await page.evaluate(() => (window as unknown as WordTestWindow).wordTest.modes)).toEqual(["view"]);
  await expect(page.getByTestId("docx-version")).toHaveText("保存版本 1");
});

test("dirty edits block candidate switching and retain the editor", async ({ page }) => {
  await page.clock.install(); const f = await fixture(page); await f.ready();
  await f.edit();
  await f.dirty(); f.candidate(); await page.clock.runFor(5100);
  await expect(page.getByRole("button", { name: "查看新稿", exact: true })).toBeDisabled();
  await expect(page.getByTestId("docx-status")).toHaveText("有未保存修改");
  expect(f.state.calls.filter(call => call === "select")).toHaveLength(0);
  expect(await page.evaluate(() => (window as unknown as WordTestWindow).wordTest.modes)).toEqual(["view", "edit"]);
});

test("a correlated save updates metadata and rebinds navigation without remounting Word", async ({ page }) => {
  await page.clock.install(); const f = await fixture(page); await f.ready();
  await f.edit();
  await f.dirty(); await page.getByTestId("docx-save").click();
  await expect(page.getByTestId("docx-status")).toHaveText("保存中");
  await page.getByTestId("docx-save").click();
  await expect.poll(() => f.state.saves.length).toBe(2);
  expect(f.state.saves[0]).toEqual(f.state.saves[1]);
  f.publish(); await page.clock.runFor(1100);
  await expect(page.getByTestId("docx-status")).toHaveText("已保存");
  await expect(page.getByTestId("docx-version")).toHaveText("保存版本 2");
  await page.getByRole("complementary", { name: "文件与章节目录" }).getByRole("button", { name: "项目人员" }).click();
  await expect.poll(() => page.evaluate(() => (window as unknown as WordTestWindow).wordTest.navigated.length)).toBe(1);
  expect(await page.evaluate(() => (window as unknown as WordTestWindow).wordTest.modes)).toEqual(["view", "edit"]);
  expect(await page.evaluate(() => (window as unknown as WordTestWindow).wordTest.destroyed)).toBe(1);
  const nav = page.getByRole("navigation", { name: "项目导航" });
  await nav.getByRole("link", { name: "项目资料" }).click();
  await nav.getByRole("link", { name: "标书编制" }).click();
  await expect(page.getByTestId("docx-status")).toHaveText("已保存");
  await expect(page.getByTestId("docx-version")).toHaveText("保存版本 2");
  expect(f.state.opens).toHaveLength(2);
});

test("safe candidate switching closes the previous session before selecting and downloads the selected version", async ({ page }) => {
  await page.clock.install(); const f = await fixture(page); await f.ready(); f.candidate();
  await page.clock.runFor(5100); f.state.calls.length = 0;
  await page.getByRole("button", { name: "查看新稿", exact: true }).click();
  await expect(page.getByTestId("docx-version")).toHaveText("保存版本 2");
  expect(f.state.calls.indexOf("close")).toBeLessThan(f.state.calls.indexOf("select"));
  const downloading = page.waitForEvent("download");
  await page.getByRole("button", { name: "下载已保存稿", exact: true }).click();
  expect((await downloading).suggestedFilename()).toContain("2");
  expect(f.state.downloads).toEqual([`${path}/docx/versions/word-v2/download`]);
});

test("a failed close cannot select the candidate or destroy the previous document", async ({ page }) => {
  await page.clock.install(); const f = await fixture(page); await f.ready(); f.candidate();
  await page.clock.runFor(5100); f.state.failClose = true;
  await page.getByRole("button", { name: "查看新稿", exact: true }).click();
  await expect(page.getByRole("alert").filter({ hasText: /\S/ }).filter({ hasText: "当前文档会话尚未安全关闭" })).toBeVisible();
  expect(f.state.calls.filter(call => call === "select")).toHaveLength(0);
  await expect(page.getByTestId("docx-version")).toHaveText("保存版本 1");
  expect(await page.evaluate(() => (window as unknown as WordTestWindow).wordTest.destroyed)).toBe(0);
});

test("an unknown authoring submission survives reload and retries the same idempotency key", async ({ page }) => {
  const f = await fixture(page); await f.ready(); f.state.loseStart = true;
  await openTool(page, "直接生成整稿");
  await page.getByRole("button", { name: "生成新稿", exact: true }).click();
  await expect(page.getByRole("button", { name: "确认同一次编制请求", exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  await page.getByRole("tab", { name: "大纲编排", exact: true }).click();
  await expect(page.getByRole("button", { name: /按修订.*生成正文/ })).toBeDisabled();
  await page.reload();
  await openTool(page, "直接生成整稿");
  await page.getByRole("button", { name: "确认同一次编制请求", exact: true }).click();
  await expect.poll(() => f.state.starts.length).toBe(2);
  expect(f.state.starts[0]).toEqual(f.state.starts[1]);
});

test("the structure remains readable before Word generation and incomplete material does not disable authoring", async ({ page }) => {
  const f = await fixture(page); f.state.current = null; f.view.current_docx = null; f.view.versions = [];
  await page.goto(`/#/bids/${project}/authoring`);
  await expect(page.getByRole("tab", { name: "大纲编排" })).toHaveAttribute("aria-selected", "true");
  await expect(page.getByLabel("章节名称", { exact: true })).toHaveValue("实施方案");
  await expect(page.getByRole("button", { name: /按修订.*生成正文/ })).toBeEnabled();
  await expect(page.getByTestId("docx-editor")).toHaveCount(0);
});

test("a failed initial read shows a retry error rather than an empty project", async ({ page }) => {
  const f = await fixture(page); f.state.failRead = true;
  await page.goto(`/#/bids/${project}/authoring`);
  await expect(page.getByRole("alert").filter({ hasText: /\S/ })).toContainText("工作台读取失败");
  await expect(page.getByText("还没有项目", { exact: true })).toHaveCount(0);
  f.state.failRead = false; await page.getByRole("button", { name: "重试", exact: true }).click();
  await expect(page.getByTestId("docx-editor")).toBeVisible();
});

for (const source of ["manual", "recovered"] as const) {
  test(`${source} Word does not inherit generated coverage despite sharing its execution`, async ({ page }, testInfo) => {
    const errors: string[] = [];
    page.on("pageerror", error => errors.push(error.message));
    const f = await fixture(page);
    const generated = f.view.versions[0];
    Object.assign(f.view, { coverage: { state: "draft", pending: 0, unreviewed: 0,
      headline: "草稿已生成，0项待补、0项待核",
      applies_to: { execution_id: generated.execution_id, version_id: generated.id, docx_sha256: generated.sha256 } } });
    f.view.current_docx = { ...generated, id: "saved-word", revision: 2, source };
    f.view.versions.unshift(f.view.current_docx);
    await page.goto(`/#/bids/${project}/export`);
    await expect(page.getByTestId("word-coverage")).toHaveText("当前查看稿 v2：覆盖待核");
    await expect(page.getByTestId("generated-coverage")).toHaveText("生成稿 v1的覆盖统计：草稿已生成，0项待补、0项待核");
    await expect(page.getByRole("button", { name: "下载 DOCX v2", exact: true })).toBeEnabled();
    expect(errors).toEqual([]);
    await page.screenshot({ path: testInfo.outputPath("word-coverage.png") });
  });
}

test("coverage follows the exact generated version and hash, and legacy identity stays unknown", async ({ page }) => {
  const f = await fixture(page);
  const generated = f.view.versions[0];
  Object.assign(f.view, { coverage: { state: "draft", pending: 2, unreviewed: 3,
    headline: "草稿已生成，2项待补、3项待核",
    applies_to: { execution_id: generated.execution_id, version_id: generated.id, docx_sha256: generated.sha256 } } });
  await page.goto(`/#/bids/${project}/export`);
  await expect(page.getByTestId("word-coverage")).toHaveText("当前查看稿 v1：草稿已生成，2项待补、3项待核");
  f.view.current_docx = { ...generated, sha256: "b".repeat(64) };
  await page.reload();
  await expect(page.getByTestId("word-coverage")).toHaveText("当前查看稿 v1：覆盖待核");
  f.view.current_docx = generated;
  Object.assign(f.view, { coverage: { state: "draft", pending: 0, unreviewed: 0, headline: "草稿已生成，0项待补、0项待核" } });
  await page.reload();
  await expect(page.getByTestId("word-coverage")).toHaveText("当前查看稿 v1：覆盖待核");
  await expect(page.getByTestId("generated-coverage")).toHaveCount(0);
});

test("saving the pinned Word downgrades its coverage without replacing the document", async ({ page }) => {
  await page.clock.install(); const f = await fixture(page);
  const generated = f.view.versions[0];
  Object.assign(f.view, { coverage: { state: "draft", pending: 0, unreviewed: 0,
    headline: "草稿已生成，0项待补、0项待核",
    applies_to: { execution_id: generated.execution_id, version_id: generated.id, docx_sha256: generated.sha256 } } });
  await f.ready();
  await f.edit();
  await f.dirty(); await page.getByTestId("docx-save").click();
  await expect(page.getByTestId("docx-status")).toHaveText("保存中");
  f.publish(); await page.clock.runFor(1100);
  await expect(page.getByTestId("docx-status")).toHaveText("已保存");
  await expect(page.getByTestId("docx-version")).toHaveText("保存版本 2");
  await page.getByRole("navigation", { name: "项目导航" }).getByRole("link", { name: "交付文件" }).click();
  await expect(page.getByTestId("word-coverage")).toHaveText("当前查看稿 v2：覆盖待核");
  await expect(page.getByTestId("generated-coverage")).toHaveText("生成稿 v1的覆盖统计：草稿已生成，0项待补、0项待核");
});

test("saved Word includes physical sources used by a response table row", async ({ page }) => {
  const f = await fixture(page);
  f.view.units = [{
    task_id: "t", chapter_id: "chapter-1", target_ids: ["target-1"], blocks: [], cell_fills: [], attachments: [],
    row_fills: [{ row_id: "noise", text: "本型号实测值为 55 dB", material_ids: ["manual"] }],
  }];
  f.view.materials = [{ material_id: "manual", title: "同版说明书", text: "Noise 55 dB", locator: {
    version_label: "旧版", generation: 2, evidence_locations: [{ unit_id: "page:1:table:0",
      physical: { locator_kind: "page_table", page_ordinal: 1, table_ordinal: 0 }, row_ordinal: 2, quote: "| Noise | 55 | dB |" }],
  } }];
  await f.ready();
  await page.getByText(/^依据 \d+$/).click();
  await expect(page.getByText("采用资料 · 同版说明书")).toBeVisible();
  await expect(page.getByText("第 2 页 · 第 1 表 · 第 3 行")).toBeVisible();
  await expect(page.getByText(/旧版.*第 2 次解析/)).toBeVisible();
  await expect(page.getByText("| Noise | 55 | dB |")).toBeVisible();
  await page.getByText("本稿采用处").click();
  await expect(page.getByText("本型号实测值为 55 dB")).toBeVisible();
});
