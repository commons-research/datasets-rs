# datasets-rs

[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](https://opensource.org/license/apache-2-0)

`datasets-rs` is a Rust workspace for discovering, inspecting, and cataloguing scientific datasets across public data repositories.

Conventional dataset discovery often relies on metadata, descriptions, and user-provided labels. This can make scientifically relevant data difficult to find when repositories are incorrectly labelled, poorly described, or contain scientific content outside their stated domain.

`datasets-rs` takes a content-oriented approach. It discovers repositories, inspects their available artifacts, and evaluates their contents using specialized scientific labelers. The resulting classifications provide evidence of scientific content that might otherwise be overlooked.

## Features

- **Multi-source discovery:** Discover datasets from Hugging Face and Zenodo, and written modularly to add new datasources as the project grows.
- **Streaming inspection:** Process artifact contents without loading entire files into memory.
- **Multiple formats** include JSON, JSONL, NDJSON, CSV, TSV, Parquet and supported plain-text files.
- **Scientific classification:** Identify content such as SMILES representations and molecular formulas, with the ability to add new content types.
- **Content-level evaluation:** Record classification results by artifact and location, including inspected and valid value counts.
- **Adaptive crawling:** Apply repository-level stopping policies to avoid unnecessary inspection.
- **Persistent storage:** Store repositories, artifacts, classifications, crawl history, and failures in SQLite.
- **Progress and logging:** Monitor downloads, artifact inspection, and crawl activity.

## Architecture

The workspace is separated into two crates, each with a distinct responsibility.

```text
External Dataset Sources
       |
       v
crawler
       |
       |-- Repository discovery
       |-- Artifact enumeration
       |-- Format filtering
       |-- Streaming downloads
       |-- Crawl policies
       |
       v
datasets-core
       |
       |-- Data inspection
       |-- Scientific labelers
       |-- Content classification
       |
       v
SQLite Database
       |
       |-- Crawl runs
       |-- Repositories
       |-- Artifacts
       |-- Classifications
       |-- Failures
```

### Sqlite Database Structure

```mermaid
erDiagram
    CRAWL_RUN {
        INTEGER id PK
        TEXT started_at
        TEXT finished_at
        INTEGER datasets_crawled
    }

    REPOSITORY {
        INTEGER id PK
        TEXT provider
        TEXT external_id
        TEXT url
        TEXT last_crawled_at
    }

    ARTIFACT {
        INTEGER id PK
        INTEGER repository_id FK
        TEXT path
        TEXT format
        INTEGER size_bytes
    }

    CLASSIFICATION {
        INTEGER artifact_id PK, FK
        TEXT content_type PK
        TEXT location PK
        INTEGER inspected
        INTEGER valid
    }

    FAILURE {
        INTEGER id PK
        INTEGER repository_id FK
        INTEGER artifact_id FK
        TEXT stage
        TEXT message
        TEXT failed_at
    }

    REPOSITORY ||--o{ ARTIFACT : contains
    ARTIFACT ||--o{ CLASSIFICATION : produces
    REPOSITORY ||--o{ FAILURE : records
    ARTIFACT o|--o{ FAILURE : "optional reference"
```

### Workspaces

#### `datasets-core`

The core library responsible for inspecting and classifying artifact contents.

It provides:

- Artifact format handling.
- JSON, tabular and Parquet visitors.
- Scientific content labelers.
- Classification results and evidence.

Scientific content types are represented by `ContentType` and evaluated through their associated `Labeler` implementations.

Additional scientific content types and labelers are welcome contributions.

#### `crawler`

The application and source integration layer responsible for discovering and retrieving datasets.

It provides:

- Dataset source implementations.
- Repository and artifact traversal.
- Streaming artifact access.
- File format filtering.
- Adaptive repository inspection policies.
- SQLite persistence.
- Command-line configuration and logging.

## Supported sources

| Source | Provider identifier | Description |
|---|---|---|
| Hugging Face | `hf` | Public Hugging Face datasets |
| Zenodo | `zenodo` | Public Zenodo records |

Additional dataset sources can be integrated through the `DatasetSource` trait.

## Supported formats

| Format | Extensions |
|---|---|
| CSV | `.csv` |
| Tabular (TSV) | `.tsv` |
| JSON | `.json` |
| JSON Lines | `.jsonl`, `.ndjson` |
| Parquet | `.parquet` |
| Plain text | `.txt` |
| SMILES text | `.smi` |

## Scientific content types

The current built-in content types are:

| Content type | Description |
|---|---|
| SMILES | Simplified Molecular Input Line Entry System representations |
| Molecular Formula | Chemical molecular formula representations |

## Quick start

### Requirements

- Rust toolchain supporting the workspace's Rust edition.
- Internet access to the selected dataset provider.

### Default crawl

The default configuration uses Hugging Face and searches for all currently supported scientific content types.

```bash
cargo run --release -p crawler -- --default
```

### Zenodo

```bash
cargo run --release -p crawler -- --default --source zenodo
```

### Custom configuration

Select a source, content types, file formats, and an optional repository limit.

```bash
cargo run --release -p crawler -- \
    --source hf \
    --content-types smiles,molecular-formula \
    --formats csv,json \
    --max-repositories 100
```

### Recrawling

Discovery revisits repositories after 30 days by default. Use `--recrawl 7` to wait seven days, `--recrawl 0` to revisit once per run, or `--recrawl anytime` to skip all previously crawled repositories.

Cancellation leaves unfinished repositories eligible for retry. An explicit `--repo` bypasses the interval.

### Specific repository

Use `--repo` with an explicit source to inspect one repository, even if it was previously crawled.

```bash
cargo run --release -p crawler -- --default --source zenodo --repo 25186507
```

### Parquet

Inspect top-level string columns using byte-range requests.

```bash
cargo run --release -p crawler -- --source hf --repo eth-sri/smiles-eval \
    --content-types smiles --formats parquet
```

## Contributing

Contributions are welcome, particularly in the following areas:

- Additional scientific content types and labelers.
- New dataset source integrations.
- Additional supported artifact formats.
- Improved classification accuracy and evaluation.
- Performance improvements and streaming inspection.
- Testing and ground-truth evaluation.

New dataset sources should implement the `DatasetSource` trait, providing repository discovery, artifact enumeration, artifact access, and provider identification.

New scientific content types should integrate with the existing `ContentType` and `Labeler` abstractions.

## License

Licensed under the Apache License, Version 2.0.

See [LICENSE](LICENSE) for details.
