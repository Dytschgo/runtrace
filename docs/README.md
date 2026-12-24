# Runtrace documentation

Start with the [installation guide](../README.md). The pages below describe the current source tree. An installed binary can be older.

| Task | Guide |
| --- | --- |
| Install on several computers, step by step | [Installation guide](install.md) |
| Run, monitor or recover a service | [Operations](operations.md) · [Connected computers](agent.md) · [Two full installations](remote-machines.md) |
| Interpret totals and coverage | [Metrics](metrics.md) · [Quota](quota-tracking.md) · [Dashboard contract](dashboard-contract.md) |
| Understand collection and storage | [Architecture](architecture.md) · [Data model](data-model.md) · [Data dictionary](data-dictionary.md) |
| Build and test | [Development](development.md) · [Dashboard design](dashboard-design.md) |
| Review capture and integrations | [Security](security.md) · [Threat model](threat-model.md) · [MCP](mcp.md) |
| Plan work | [Known limits](known-limitations.md) · [Roadmap](roadmap.md) |

## Historical evidence

Earlier results describe specific builds and machines. Recheck them before applying them to a different installation.

- [First verification](history/verification-first-checkpoint.md), [November Windows qualification](history/verification.md) and [integration observations](history/integration-evidence.md)
- November reviews on [6](history/hill-climb-20261106.md), [17](history/hill-climb-20261117.md), [18](history/hill-climb-20261118.md) and [19](history/hill-climb-20261119.md) November, plus [search and tokens](history/search-and-token-visibility-20261106.md)
- [Performance self-review](history/self-review.md), [compression measurements](performance-and-compression.md), [scoring plan](history/hill-climb-delusional.md) and [round log](history/hill-climb-delusional-log.md)
- [Selected design](design-exploration/r3/fable-style.html). To inspect earlier rounds without changing the checkout, run `git archive 6bf94d9 docs/design-exploration/r1 docs/design-exploration/r2` from the repository root and redirect the output to a new tar file. The two historical rounds contain 153 files.
