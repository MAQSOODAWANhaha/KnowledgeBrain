# KnowledgeBrain

KnowledgeBrain provides product-document search and tender authoring. Rust runs the HTTP API, knowledge workers, and shared services. Python runs DocReader and the tender analysis and authoring workflows.

- [Product context](PRODUCT.md) and [interface design](DESIGN.md)
- [Domain documentation](docs/README.md), including [knowledge retrieval](docs/knowledge-base/README.md) and the [tender workflow](docs/tender/workflow.md)
- [Current tender handoff](docs/tender/README.md#当前状态交接)

## Deploy

Follow the [deployment guide](deploy/README.md) for environment configuration, startup, local ports, and release gates. Database migration and ownership rules are in the [platform documentation](docs/platform/README.md#数据库迁移与业务归属).

## Develop

Start with the [working agreements](AGENTS.md) and the [engineering and verification standards](docs/code-standards.md). For component setup, see [Web](web/README.md), [DocReader](services/docreader/README.md), and the [Python tender runbook](docs/tender/runbook.md).
