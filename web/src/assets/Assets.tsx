import { Badge } from "@astryxdesign/core/Badge";
import { FileInput } from "@astryxdesign/core/FileInput";
import { Banner } from "@astryxdesign/core/Banner";
import { Button } from "@astryxdesign/core/Button";
import { Card } from "@astryxdesign/core/Card";
import { Dialog, DialogHeader } from "@astryxdesign/core/Dialog";
import { EmptyState } from "@astryxdesign/core/EmptyState";
import { HStack } from "@astryxdesign/core/HStack";
import { IconButton } from "@astryxdesign/core/IconButton";
import { Link } from "@astryxdesign/core/Link";
import { pixel, Table } from "@astryxdesign/core/Table";
import { Text } from "@astryxdesign/core/Text";
import { TreeList, type TreeListItemData } from "@astryxdesign/core/TreeList";
import { VStack } from "@astryxdesign/core/VStack";
import { Plus } from "lucide-react";
import { TextInput } from "@astryxdesign/core/TextInput";
import { type ReactNode, useCallback, useEffect, useMemo, useState } from "react";
import { useToast } from "@astryxdesign/core/Toast";
import {
  type Doc,
  type Product,
  type Version,
  type Workspace,
  api,
  slugify,
} from "../api";
import { PageHeader, type Crumb } from "../shell/PageHeader";
import { SideNavSection } from "@astryxdesign/core/SideNav";
import { Tab as TabItem, TabList } from "@astryxdesign/core/TabList";
import { type AssetRoute, assetDocHref, assetVersionHref, go } from "../hash";
import { Shell } from "../Shell";
import { DocumentDetail } from "./DocumentDetail";
import { VersionFaqPanel } from "./VersionFaqPanel";
import { VersionSyncPanel } from "./VersionSyncPanel";

const parseLabels: Record<string, string> = {
  pending: "排队中", processing: "解析中", finalizing: "建立索引", completed: "已解析",
  failed: "解析失败", cancelled: "已取消", deleting: "删除中", deleted: "已删除",
};

function parseStatus(s: string | object): string {
  const value = typeof s === "string" ? s : Object.keys(s as object)[0] ?? "";
  return parseLabels[value] ?? value;
}

function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

function liveVersions(list: Version[]): Version[] {
  return list.filter((version) => version.status !== "archived");
}

const DEFAULT_LIBRARY_FOLDERS = ["资质证照", "体系认证", "业绩案例", "服务能力"];

function productLineWorkspaces(workspaces: Workspace[]): Workspace[] {
  return workspaces.filter(
    (item) => item.kind === "product_line" || (item.kind !== "company" && item.slug !== "company"),
  );
}

async function ensureCompanyWorkspace(workspaces: Workspace[]): Promise<Workspace> {
  const existing = workspaces.find((item) => item.kind === "company" || item.slug === "company");
  if (existing) return existing;
  return api.createWorkspace({ name: "公司资料", slug: "company", kind: "company" });
}

async function ensureLibraryFolders(workspaceId: string): Promise<Product[]> {
  const products = await api.products(workspaceId);
  if (products.length > 0) return products;
  await Promise.all(
    DEFAULT_LIBRARY_FOLDERS.map((folder) =>
      api.createProduct(workspaceId, { name: folder, slug: slugify(folder), kind: "library" }),
    ),
  );
  return api.products(workspaceId);
}

async function productsOnLines(lines: Workspace[]): Promise<Array<readonly [string, Product[]]>> {
  return Promise.all(
    lines.map(async (line) => {
      const products = (await api.products(line.id)).filter((product) => product.kind !== "library");
      return [line.id, products] as const;
    }),
  );
}

async function versionsForProducts(ids: string[]): Promise<Record<string, Version[]>> {
  const versions = await Promise.all(
    ids.map(async (id) => [id, liveVersions(await api.versions(id))] as const),
  );
  return Object.fromEntries(versions);
}

type CreateKind = "folder" | "line" | "product" | "version";
type CreateRequest = { kind: CreateKind; parentId?: string };

function keyOf(route: AssetRoute): string {
  switch (route.kind) {
    case "company":
      return "company";
    case "folder":
      return route.versionId ? `folder:${route.folderId}:${route.versionId}` : `folder:${route.folderId}`;
    case "lines":
      return "lines";
    case "line":
      return `line:${route.lineId}`;
    case "product":
      return `product:${route.productId}`;
    case "version":
      return `version:${route.versionId}`;
    case "doc":
      return `doc:${route.docId}`;
  }
}

function ancestors(route: AssetRoute): string[] {
  switch (route.kind) {
    case "company":
      return ["company"];
    case "folder":
      return ["company", `folder:${route.folderId}`];
    case "lines":
      return ["lines"];
    case "line":
      return ["lines", `line:${route.lineId}`];
    case "product":
      return ["lines", `line:${route.lineId}`, `product:${route.productId}`];
    case "version":
      return ["lines", `line:${route.lineId}`, `product:${route.productId}`];
    case "doc":
      if ("folderId" in route) return ["company", `folder:${route.folderId}`];
      return ["lines", `line:${route.lineId}`, `product:${route.productId}`];
  }
}

function selectedAsset(route: AssetRoute): { productId: string | null; versionId: string | undefined } {
  if (route.kind === "folder") return { productId: route.folderId, versionId: route.versionId };
  if (route.kind === "product") return { productId: route.productId, versionId: undefined };
  if (route.kind === "version") return { productId: route.productId, versionId: route.versionId };
  if (route.kind === "doc") {
    return {
      productId: "folderId" in route ? route.folderId : route.productId,
      versionId: route.versionId,
    };
  }
  return { productId: null, versionId: undefined };
}

function routeFolder(folders: Product[], route: AssetRoute): Product | null {
  const folderId =
    route.kind === "folder"
      ? route.folderId
      : route.kind === "doc" && "folderId" in route
        ? route.folderId
        : "";
  return folders.find((item) => item.id === folderId) ?? null;
}

function routeLine(lines: Workspace[], route: AssetRoute): Workspace | null {
  if (!("lineId" in route)) return null;
  return lines.find((item) => item.id === route.lineId) ?? null;
}

function routeProduct(
  line: Workspace | null,
  productsByLine: Record<string, Product[]>,
  route: AssetRoute,
): Product | null {
  const showsProduct =
    route.kind === "product" ||
    route.kind === "version" ||
    (route.kind === "doc" && "productId" in route);
  if (!line || !showsProduct || !("productId" in route)) return null;
  return (productsByLine[line.id] ?? []).find((item) => item.id === route.productId) ?? null;
}

/** An explicit version wins. Otherwise the current one, then the first live row. */
function listedVersionId(selectedVersionId: string | undefined, versions: Version[]): string | undefined {
  return selectedVersionId ?? versions.find((version) => version.current)?.id ?? versions[0]?.id;
}

function versionIdsToLoad(route: AssetRoute, open: Set<string>): string[] {
  const ids: string[] = [];
  if (route.kind === "folder") ids.push(route.folderId);
  if (route.kind === "product" || route.kind === "version") ids.push(route.productId);
  if (route.kind === "doc") ids.push("folderId" in route ? route.folderId : route.productId);
  for (const key of open) {
    if (key.startsWith("folder:") || key.startsWith("product:")) ids.push(key.split(":")[1]);
  }
  return [...new Set(ids)];
}

function routeInLibrary(route: AssetRoute): boolean {
  return route.kind === "company" || route.kind === "folder" || (route.kind === "doc" && "folderId" in route);
}

function assetCrumbs({
  route,
  docs,
  folder,
  line,
  product,
  version,
}: {
  route: AssetRoute;
  docs: Doc[];
  folder: Product | null;
  line: Workspace | null;
  product: Product | null;
  version: Version | null;
}): Crumb[] {
  const fileName = route.kind === "doc" ? (docs.find((doc) => doc.id === route.docId)?.file_name ?? "文件") : "";
  const tail = routeInLibrary(route)
    ? libraryCrumbs(route, folder, version, fileName)
    : productLineCrumbs(route, line, product, version, fileName);
  return [{ label: "知识资产" }, ...tail];
}

function libraryCrumbs(
  route: AssetRoute,
  folder: Product | null,
  version: Version | null,
  fileName: string,
): Crumb[] {
  const items: Crumb[] = [{ label: "公司资料", href: route.kind === "company" ? undefined : "/library" }];
  if (route.kind === "company") return items;
  const folderId = "folderId" in route ? route.folderId : "";
  const folderName = folder?.name ?? "分类";
  if (route.kind === "folder" && !route.versionId) {
    items.push({ label: folderName });
    return items;
  }
  items.push({ label: folderName, href: `/library/${folderId}` });
  if (route.kind === "folder") {
    items.push({ label: version?.label ?? "版本" });
    return items;
  }
  items.push({
    label: version?.label ?? "版本",
    href: `/library/${folderId}/${route.kind === "doc" && "versionId" in route ? route.versionId : ""}`,
  });
  items.push({ label: fileName });
  return items;
}

function productLineCrumbs(
  route: AssetRoute,
  line: Workspace | null,
  product: Product | null,
  version: Version | null,
  fileName: string,
): Crumb[] {
  const items: Crumb[] = [{ label: "产品线", href: route.kind === "lines" ? undefined : "/products" }];
  if (route.kind === "lines") return items;
  const lineId = "lineId" in route ? route.lineId : "";
  const lineName = line?.name ?? "产品线";
  if (route.kind === "line") {
    items.push({ label: lineName });
    return items;
  }
  items.push({ label: lineName, href: `/products/${lineId}` });
  const productId = "productId" in route ? route.productId : "";
  const productName = product?.name ?? "产品";
  if (route.kind === "product") {
    items.push({ label: productName });
    return items;
  }
  items.push({ label: productName, href: `/products/${lineId}/${productId}` });
  const verLabel = version?.label ?? "版本";
  if (route.kind === "version") {
    items.push({ label: verLabel });
    return items;
  }
  const versionId = route.kind === "doc" && "versionId" in route ? route.versionId : version?.id ?? "";
  items.push({ label: verLabel, href: `/products/${lineId}/${productId}/${versionId}` });
  items.push({ label: fileName });
  return items;
}

function assetTitle(
  route: AssetRoute,
  folder: Product | null,
  line: Workspace | null,
  product: Product | null,
  version: Version | null,
  docs: Doc[],
): string {
  if (route.kind === "company") return "公司资料";
  if (route.kind === "folder") return folder?.name ?? "分类";
  if (route.kind === "lines") return "产品线";
  if (route.kind === "line") return line?.name ?? "产品线";
  if (route.kind === "product") return product?.name ?? "产品";
  if (route.kind === "doc") return docs.find((doc) => doc.id === route.docId)?.file_name ?? "文件";
  return version?.label ?? "版本";
}

function createActionLabel(route: AssetRoute, version: Version | null): string | undefined {
  if (route.kind === "doc" || route.kind === "version" || (route.kind === "folder" && version)) return undefined;
  if (route.kind === "company") return "新建分类";
  if (route.kind === "lines") return "新建产品线";
  if (route.kind === "line") return "新建产品";
  return "新建版本";
}

function createTitle(kind: CreateKind | undefined): string {
  if (kind === "folder") return "新建分类";
  if (kind === "line") return "新建产品线";
  if (kind === "product") return "新建产品";
  return "新建版本";
}

function versionNodes(
  versions: Version[],
  href: (version: Version) => string,
  isSelected: (version: Version) => boolean,
): TreeListItemData[] {
  return versions.map((version) => ({
    id: `version:${version.id}`,
    label: version.current ? `${version.label} · 当前` : version.label,
    href: `#${href(version)}`,
    isSelected: isSelected(version),
  }));
}

function libraryFolderNode(
  folder: Product,
  versions: Version[],
  route: AssetRoute,
  open: Set<string>,
  selected: string,
  endContent: ReactNode,
): TreeListItemData {
  return {
    id: `folder:${folder.id}`,
    label: folder.name,
    href: `#/library/${folder.id}`,
    isSelected: selected === `folder:${folder.id}`,
    isExpanded: open.has(`folder:${folder.id}`),
    endContent,
    children: versions.length > 1
      ? versionNodes(
          versions,
          (version) => `/library/${folder.id}/${version.id}`,
          (version) => route.kind === "folder" && route.versionId === version.id,
        )
      : undefined,
  };
}

function lineProductNode(
  lineId: string,
  product: Product,
  versions: Version[],
  route: AssetRoute,
  open: Set<string>,
  selected: string,
  endContent: ReactNode,
): TreeListItemData {
  return {
    id: `product:${product.id}`,
    label: product.name,
    href: `#/products/${lineId}/${product.id}`,
    isSelected: selected === `product:${product.id}`,
    isExpanded: open.has(`product:${product.id}`),
    endContent,
    children: versions.length
      ? versionNodes(
          versions,
          (version) => `/products/${lineId}/${product.id}/${version.id}`,
          (version) => route.kind === "version" && route.versionId === version.id,
        )
      : undefined,
  };
}

function assetCatalog({
  route,
  open,
  folders,
  lines,
  productsByLine,
  versionsByProduct,
  onCreate,
}: {
  route: AssetRoute;
  open: Set<string>;
  folders: Product[];
  lines: Workspace[];
  productsByLine: Record<string, Product[]>;
  versionsByProduct: Record<string, Version[]>;
  onCreate: (request: CreateRequest) => void;
}): TreeListItemData[] {
  const selected = keyOf(route);
  const add = (label: string, kind: CreateKind, parentId?: string) => (
    <IconButton
      size="sm"
      variant="ghost"
      label={label}
      icon={<Plus size={14} />}
      onClick={(event) => {
        event.preventDefault();
        event.stopPropagation();
        onCreate({ kind, parentId });
      }}
    />
  );
  return [
    {
      id: "company",
      label: "公司资料",
      href: "#/library",
      isSelected: selected === "company",
      isExpanded: open.has("company"),
      endContent: add("新建分类", "folder"),
      children: folders.map((folder) => libraryFolderNode(
        folder,
        versionsByProduct[folder.id] ?? [],
        route,
        open,
        selected,
        add("新建版本", "version", folder.id),
      )),
    },
    {
      id: "lines",
      label: "产品线",
      href: "#/products",
      isSelected: selected === "lines",
      isExpanded: open.has("lines"),
      endContent: add("新建产品线", "line"),
      children: lines.map((line) => {
        const products = productsByLine[line.id] ?? [];
        return {
          id: `line:${line.id}`,
          label: line.name,
          href: `#/products/${line.id}`,
          isSelected: selected === `line:${line.id}`,
          isExpanded: open.has(`line:${line.id}`),
          endContent: (
            <HStack gap={1} vAlign="center">
              {products.length > 0 && <Badge variant="neutral" label={String(products.length)} />}
              {add("新建产品", "product", line.id)}
            </HStack>
          ),
          children: products.map((product) => lineProductNode(
            line.id,
            product,
            versionsByProduct[product.id] ?? [],
            route,
            open,
            selected,
            add("新建版本", "version", product.id),
          )),
        };
      }),
    },
  ];
}

export function Assets({ email, route }: { email: string; route: AssetRoute }) {
  const showToast = useToast();
  const notify = (message: string, error = false) => showToast({ type: error ? "error" : "info", body: message });
  const [err, setErr] = useState("");
  const [company, setCompany] = useState<Workspace | null>(null);
  const [folders, setFolders] = useState<Product[]>([]);
  const [lines, setLines] = useState<Workspace[]>([]);
  const [productsByLine, setProductsByLine] = useState<Record<string, Product[]>>({});
  const [versionsByProduct, setVersionsByProduct] = useState<Record<string, Version[]>>({});
  const [docs, setDocs] = useState<Doc[]>([]);
  const [open, setOpen] = useState<Set<string>>(() => new Set(["company", "lines"]));
  const [create, setCreate] = useState<CreateRequest | null>(null);
  const [name, setName] = useState("");

  const ensureVersions = useCallback(
    async (productId: string): Promise<Version[]> => {
      if (versionsByProduct[productId]) return versionsByProduct[productId];
      const live = liveVersions(await api.versions(productId));
      setVersionsByProduct((current) => ({ ...current, [productId]: live }));
      return live;
    },
    [versionsByProduct],
  );

  async function reloadTree() {
    const all = await api.workspaces();
    const workspace = await ensureCompanyWorkspace(all);
    setCompany(workspace);
    const products = await ensureLibraryFolders(workspace.id);
    setFolders(products);
    const productLines = productLineWorkspaces(all);
    setLines(productLines);
    const rows = await productsOnLines(productLines);
    setProductsByLine(Object.fromEntries(rows));
    const ids = [
      ...products.map((product) => product.id),
      ...rows.flatMap(([, lineProducts]) => lineProducts.map((product) => product.id)),
    ];
    const versions = await versionsForProducts(ids);
    setVersionsByProduct((current) => ({ ...current, ...versions }));
  }

  useEffect(() => {
    setOpen((current) => {
      const next = new Set(current);
      for (const key of ancestors(route)) next.add(key);
      return next;
    });
  }, [route]);

  useEffect(() => {
    void reloadTree().catch((error) => setErr(errorMessage(error, "加载失败")));
  }, []);

  useEffect(() => {
    void Promise.all(versionIdsToLoad(route, open).map((id) => ensureVersions(id).catch(() => [])));
  }, [route, open, ensureVersions]);

  const { productId: selectedProductId, versionId: selectedVersionId } = selectedAsset(route);

  const reloadCurrentDocs = useCallback(async () => {
    if (!selectedProductId) return;
    const versions = await ensureVersions(selectedProductId);
    const versionId = listedVersionId(selectedVersionId, versions);
    if (!versionId) return;
    setDocs(await api.documents(selectedProductId, versionId).catch(() => []));
  }, [selectedProductId, selectedVersionId, ensureVersions]);

  useEffect(() => {
    let cancelled = false;
    async function loadDocs() {
      if (!selectedProductId) {
        setDocs([]);
        return;
      }
      const versions = await ensureVersions(selectedProductId);
      const versionId = listedVersionId(selectedVersionId, versions);
      if (!versionId) {
        setDocs([]);
        return;
      }
      const list = await api.documents(selectedProductId, versionId).catch(() => []);
      if (!cancelled) setDocs(list);
    }
    void loadDocs();
    return () => {
      cancelled = true;
    };
  }, [selectedProductId, selectedVersionId, ensureVersions]);

  async function submitCreate() {
    if (!create || !name.trim()) return;
    try {
      if (create.kind === "folder") {
        if (!company) return;
        const folder = await api.createProduct(company.id, { name: name.trim(), slug: slugify(name), kind: "library" });
        setCreate(null);
        setName("");
        await reloadTree();
        go(`/library/${folder.id}`);
        return;
      }
      if (create.kind === "line") {
        const line = await api.createWorkspace({ name: name.trim(), slug: slugify(name), kind: "product_line" });
        setCreate(null);
        setName("");
        await reloadTree();
        go(`/products/${line.id}`);
        return;
      }
      if (create.kind === "product") {
        const lineId = create.parentId;
        if (!lineId) return;
        const product = await api.createProduct(lineId, { name: name.trim(), slug: slugify(name), kind: "product" });
        setCreate(null);
        setName("");
        await reloadTree();
        go(`/products/${lineId}/${product.id}`);
        return;
      }
      const productId = create.parentId;
      if (!productId) return;
      const version = await api.createVersion(productId, name.trim());
      setCreate(null);
      setName("");
      setVersionsByProduct((current) => {
        const next = { ...current };
        delete next[productId];
        return next;
      });
      const lineId = lines.find((line) => (productsByLine[line.id] ?? []).some((product) => product.id === productId))?.id;
      if (folders.some((folder) => folder.id === productId)) go(`/library/${productId}/${version.id}`);
      else if (lineId) go(`/products/${lineId}/${productId}/${version.id}`);
    } catch (error) {
      notify(errorMessage(error, "创建失败"), true);
    }
  }

  const folder = routeFolder(folders, route);
  const line = routeLine(lines, route);
  const product = routeProduct(line, productsByLine, route);
  const versions = selectedProductId ? (versionsByProduct[selectedProductId] ?? []) : [];
  const version = selectedVersionId
    ? versions.find((item) => item.id === selectedVersionId) ?? null
    : versions.find((item) => item.current) ?? versions[0] ?? null;
  const crumbs = useMemo(
    () => assetCrumbs({ route, docs, folder, line, product, version }),
    [route, docs, folder, line, product, version],
  );
  const title = assetTitle(route, folder, line, product, version, docs);
  const actionLabel = createActionLabel(route, version);
  const catalog = assetCatalog({
    route,
    open,
    folders,
    lines,
    productsByLine,
    versionsByProduct,
    onCreate: (request) => setCreate(request),
  });

  function openCreateFromSelection() {
    if (route.kind === "company") setCreate({ kind: "folder" });
    else if (route.kind === "lines") setCreate({ kind: "line" });
    else if (route.kind === "line") setCreate({ kind: "product", parentId: route.lineId });
    else if (route.kind === "folder") setCreate({ kind: "version", parentId: route.folderId });
    else if (route.kind === "product") setCreate({ kind: "version", parentId: route.productId });
  }

  async function upload(files: File[]) {
    const productId = selectedProductId;
    const versionId = version?.id;
    if (!productId) return;
    if (!versionId) {
      notify("请先新建版本，再上传文件", true);
      return;
    }
    await Promise.all(files.map((file) => api.ingest(productId, versionId, file)));
    notify("已入库");
    setDocs(await api.documents(productId, versionId).catch(() => []));
    await reloadTree();
  }

  return (
    <Shell
      root="assets"
      email={email}
      header={<PageHeader crumbs={crumbs} title={title} actions={
        actionLabel ? <Button type="button" label={actionLabel} variant="primary" onClick={openCreateFromSelection} /> : undefined
      } />}
      panel={{
        title: "知识资产",
        label: "资料导航",
        children: <SideNavSection title="资料目录">
          <TreeList key={[...open].sort().join("|")} aria-label="资料目录" density="compact" variant="noGuides" items={catalog} />
        </SideNavSection>,
      }}
    >
      <VStack gap={4} padding={6} isScrollable height="100%">
        {err && (
          <Banner
            role="alert"
            status="error"
            title="资料目录读取失败，已有资料不会因此被清空。"
            description={err}
            endContent={<Button size="sm" label="重试" onClick={() => { setErr(""); void reloadTree().catch((error) => setErr(errorMessage(error, "加载失败"))); }} />}
          />
        )}
        <AssetRouteBody
          route={route}
          line={line}
          productsByLine={productsByLine}
          folders={folders}
          lines={lines}
          versions={versions}
          version={version}
          docs={docs}
          selectedProductId={selectedProductId}
          onUpload={(files) => upload(files).catch((error) => notify(errorMessage(error, "上传失败"), true))}
          onDocsChanged={() => { void reloadCurrentDocs(); }}
        />
      </VStack>
      <CreateAssetDialog
        request={create}
        name={name}
        onName={setName}
        onClose={() => setCreate(null)}
        onSubmit={() => void submitCreate()}
      />
    </Shell>
  );
}

function AssetRouteBody({
  route,
  line,
  productsByLine,
  folders,
  lines,
  versions,
  version,
  docs,
  selectedProductId,
  onUpload,
  onDocsChanged,
}: {
  route: AssetRoute;
  line: Workspace | null;
  productsByLine: Record<string, Product[]>;
  folders: Product[];
  lines: Workspace[];
  versions: Version[];
  version: Version | null;
  docs: Doc[];
  selectedProductId: string | null;
  onUpload: (files: File[]) => void;
  onDocsChanged: () => void;
}) {
  return (
    <>
      {route.kind === "company" && (
        <Pane empty={folders.length === 0} emptyTitle="还没有分类">
          <NameTable nameHeader="分类" rows={folders.map((folder) => ({ key: folder.id, href: `/library/${folder.id}`, name: folder.name }))} />
        </Pane>
      )}
      {route.kind === "lines" && (
        <Pane empty={lines.length === 0} emptyTitle="还没有产品线">
          <NameTable nameHeader="产品线" rows={lines.map((item) => ({ key: item.id, href: `/products/${item.id}`, name: item.name }))} />
        </Pane>
      )}
      {route.kind === "line" && line && (
        <Pane empty={(productsByLine[line.id] ?? []).length === 0} emptyTitle="还没有产品">
          <NameTable
            nameHeader="产品"
            rows={(productsByLine[line.id] ?? []).map((item) => ({ key: item.id, href: `/products/${line.id}/${item.id}`, name: item.name }))}
          />
        </Pane>
      )}
      {(route.kind === "product" || (route.kind === "folder" && !route.versionId && versions.length !== 1)) && (
        <Pane empty={versions.length === 0} emptyTitle="还没有版本">
          <NameTable
            nameHeader="版本"
            rows={versions.map((item) => ({
              key: item.id,
              href: route.kind === "folder" ? `/library/${route.folderId}/${item.id}` : `/products/${route.lineId}/${route.productId}/${item.id}`,
              name: item.label,
              badge: item.current ? "当前" : undefined,
              badgeColor: "go",
            }))}
          />
        </Pane>
      )}
      {route.kind === "doc" && version?.id ? (
        <DocumentDetail docId={route.docId} backHref={assetVersionHref(route, version.id)} />
      ) : null}
      {(route.kind === "version" || (route.kind === "folder" && Boolean(version))) && selectedProductId && version && (
        <VersionAssetTabs
          key={`${selectedProductId}:${version.id}`}
          route={route}
          productId={selectedProductId}
          version={version}
          docs={docs}
          onUpload={onUpload}
          onDocsChanged={onDocsChanged}
        />
      )}
    </>
  );
}

function VersionAssetTabs({
  route,
  productId,
  version,
  docs,
  onUpload,
  onDocsChanged,
}: {
  route: AssetRoute;
  productId: string;
  version: Version;
  docs: Doc[];
  onUpload: (files: File[]) => void;
  onDocsChanged: () => void;
}) {
  const [tab, setTab] = useState<"files" | "faqs" | "sync">("files");
  const [faqCount, setFaqCount] = useState<number | null>(null);
  const [syncCount, setSyncCount] = useState<number | null>(null);

  return (
    <VStack gap={4}>
      <TabList aria-label="版本资产视图" value={tab} onChange={(value) => setTab(value as "files" | "faqs" | "sync")}>
        <TabItem value="files" label={`文件 ${docs.length}`} />
        <TabItem value="faqs" label={faqCount != null ? `FAQ ${faqCount}` : "FAQ"} />
        <TabItem value="sync" label={syncCount != null ? `增量同步 ${syncCount}` : "增量同步"} />
      </TabList>
      {tab === "files" && (
        <>
          <Card>
            <FileInput
              label="上传资料文件"
              mode="dropzone"
              isMultiple
              value={null}
              onChange={(files) => {
                const list = Array.isArray(files) ? files : files ? [files] : [];
                if (list.length) onUpload(list);
              }}
            />
          </Card>
          <Card padding={0}>
            {docs.length === 0 ? (
              <EmptyState title="还没有文件" description="上传后系统会解析并建立检索，状态显示为「可检索」后即可在编制中引用。" />
            ) : (
              <NameTable
                nameHeader="文件"
                rows={docs.map((doc) => {
                  const failed = doc.error_message && /ocr_error|caption_error|vlm not configured/i.test(doc.error_message);
                  return {
                    key: doc.id || doc.file_name,
                    href: assetDocHref(route, version.id, doc.id),
                    name: doc.file_name || doc.title,
                    desc: doc.error_message ? `${failed ? "图片内容未能识别" : "处理失败"}：${doc.error_message}` : undefined,
                    badge: failed ? "图像失败" : doc.index_ready ? "可检索" : parseStatus(doc.parse_status) || "解析中",
                    badgeColor: failed || /^failed$/.test(String(doc.parse_status)) ? "stop" as const : doc.index_ready ? "go" as const : "wait" as const,
                  };
                })}
              />
            )}
          </Card>
        </>
      )}
      {tab === "faqs" && (
        <VersionFaqPanel productId={productId} versionId={version.id} onCountChange={setFaqCount} />
      )}
      {tab === "sync" && (
        <VersionSyncPanel
          productId={productId}
          versionId={version.id}
          onCountChange={setSyncCount}
          onDocsChanged={onDocsChanged}
        />
      )}
    </VStack>
  );
}

function CreateAssetDialog({
  request,
  name,
  onName,
  onClose,
  onSubmit,
}: {
  request: CreateRequest | null;
  name: string;
  onName: (value: string) => void;
  onClose: () => void;
  onSubmit: () => void;
}) {
  return (
    <Dialog isOpen={!!request} onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogHeader title={createTitle(request?.kind)} onOpenChange={(open) => { if (!open) onClose(); }} />
      <form onSubmit={(event) => { event.preventDefault(); onSubmit(); }}>
        <VStack gap={4}>
          <TextInput id="asset-name" label="名称" value={name} onChange={onName} hasAutoFocus />
          <HStack gap={2} hAlign="end">
            <Button variant="secondary" type="button" label="取消" onClick={onClose} />
            <Button type="submit" variant="primary" label="建立" />
          </HStack>
        </VStack>
      </form>
    </Dialog>
  );
}

function Pane({
  empty,
  emptyTitle,
  children,
}: {
  empty: boolean;
  emptyTitle: string;
  children: ReactNode;
}) {
  return <Card padding={0}>{empty ? <EmptyState title={emptyTitle} description="用页头右上角的按钮新建。" /> : children}</Card>;
}

const badgeVariant = { sky: "info", gray: "neutral", go: "success", wait: "warning", stop: "error" } as const;

function NameTable({
  nameHeader,
  rows,
}: {
  nameHeader: string;
  rows: { key: string; href?: string; name: string; desc?: string; badge?: string; badgeColor?: keyof typeof badgeVariant }[];
}) {
  const name = {
    key: "name" as const,
    header: nameHeader,
    renderCell: (row: (typeof rows)[number]) => (
      <VStack gap={0}>
        {row.href ? <Link href={`#${row.href}`}>{row.name}</Link> : <Text weight="semibold">{row.name}</Text>}
        {row.desc ? <Text type="supporting">{row.desc}</Text> : null}
      </VStack>
    ),
  };
  const status = {
    key: "badge" as const,
    header: "状态",
    width: pixel(140),
    renderCell: (row: (typeof rows)[number]) => row.badge ? <Badge variant={badgeVariant[row.badgeColor ?? "sky"]} label={row.badge} /> : null,
  };
  return <Table hasHover idKey="key" data={rows} columns={rows.some((row) => row.badge) ? [name, status] : [name]} />;
}
