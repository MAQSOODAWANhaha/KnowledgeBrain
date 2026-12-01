# 投标台

投标台使用 Vite、React 和 Astryx。外壳样式见 [DESIGN.md](../DESIGN.md)，项目导航和 DOCX 编辑流程见[工作台文档](../docs/tender/workbench.md)。

## 本地开发

```bash
npm ci --prefix web
npm --prefix web run dev
```

开发服务器通过 [Vite 配置](vite.config.ts)代理 API。用 `KB_LIVE_API_URL` 指定代理目标，使用 Caddy 时填它的 HTTPS 地址。宿主端口与浏览器入口见[本地部署指南](../deploy/README.md#本地入口与可选网络覆盖)。

`npm --prefix web run build` 生成 `web/dist`。从宿主 API 提供构建产物时，将 `KNOWLEDGEBRAIN_WEB_ROOT` 指向该目录。测试和发布检查见[工程与验收标准](../docs/code-standards.md#5-四级验收矩阵全项目适用严禁互相替代)。
