# Servidor OPDS Local — Rust

Servidor OPDS em Rust para servir uma biblioteca de e-books local. Expõe um
catálogo OPDS, uma interface web, API JSON, download de arquivos, cache de
capas e varredura automática da biblioteca.

## Requisitos

- Docker (recomendado) ou Rust 1.100+

## Rodar com Docker

```bash
docker compose up -d --build
```

A interface web fica em `http://localhost:8081/` e o catálogo OPDS em
`http://localhost:8081/opds`.

> A pasta da biblioteca é montada como `/books` (somente leitura). Aponte a
> variável `BOOKS_DIR` (no arquivo `.env`, que não é versionado) para a sua
> pasta de livros:
>
> ```dotenv
> BOOKS_DIR=/caminho/para/sua/biblioteca
> ```

Para acompanhar os logs:

```bash
docker compose logs -f
```

Para parar:

```bash
docker compose down
```

## Desenvolvimento local (sem Docker)

```bash
cargo build --release
PORT=8081 LIBRARY_PATH=/caminho/para/sua/biblioteca SCAN_INTERVAL_SECONDS=5 \
  ./target/release/local-opds-server
```

Healthcheck usado pelo container:

```bash
PORT=8081 ./target/release/local-opds-server --healthcheck && echo ok
```

## Variáveis de ambiente

| Variável | Padrão | Descrição |
|---|---|---|
| `LIBRARY_PATH` | `./books` | Pasta da biblioteca (no container: `/books`) |
| `PORT` | `8081` | Porta HTTP |
| `SCAN_INTERVAL_SECONDS` | `5` | Intervalo mínimo da varredura (mínimo efetivo: 1s) |
| `COVER_CACHE_BYTES` | `33554432` | Limite do cache LRU de capas (32 MiB) |
| `OPDS_USERNAME` / `OPDS_PASSWORD` | vazio | Basic Auth; ativa só se ambos forem preenchidos |
| `WEB_DIR` | `./web` ou pasta do executável | Diretório dos arquivos da interface web |

## Funcionalidades

- Catálogo OPDS: `/opds`, `/opds/books`, `/opds/recent`, `/opds/authors`,
  `/opds/author/<id>`, `/opds/tags`, `/opds/tag/<id>`, `/opds/search`,
  `/opds/search.xml`.
- API JSON: `/api/books`, `/api/authors`, `/api/tags`, `/api/stats`.
- Capas em `/cover/<id>` (embutida ou SVG gerada) com cache LRU em memória.
- Download em `/book/<id>/<formato>` com `Range`/`206`/`416`, `HEAD` e
  `Content-Disposition`.
- Scanner em background com detecção de arquivo ainda em cópia, remoção,
  atualização e sidecar `.opds-metadata.json`.
- Metadados: EPUB (container.xml + OPF, com fallback regex para XML inválido),
  PDF (título/autor via `lopdf`), CBZ (primeira imagem em ordem natural), FB2
  (título, autores, gêneros e capa base64), fallback por nome de arquivo.
- Busca sem acento/maiúsculas, IDs SHA-1, UUID v5 e datas ISO.
- Basic Auth com comparação em tempo constante, `OPTIONS`, `robots.txt`,
  headers de segurança e `X-Forwarded-Proto`/`Host` para montar URLs absolutas.
