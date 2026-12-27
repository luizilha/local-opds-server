# Servidor OPDS Local — Rust

Port paralelo em Rust do `local-opds-server` (Python). Expõe exatamente os mesmos
endpoints, formatos de resposta, autenticação, cache de capas, varredura da
biblioteca e interface web, para permitir comparação lado a lado e substituição
sem mudanças nos clientes.

## Rodar em paralelo ao Python

O Python continua na porta `8081`. O Rust sobe na porta `8082`, lendo a mesma
biblioteca `/home/luizilha/Books` (somente leitura):

```bash
cd /home/luizilha/Documents/local-opds-server-rs
docker compose up -d --build
curl http://127.0.0.1:8082/health
```

A interface web fica em `http://localhost:8082/` e o catálogo OPDS em
`http://localhost:8082/opds`.

Para acompanhar logs:

```bash
docker compose logs -f
```

Para parar:

```bash
docker compose down
```

## Substituir de vez o Python

Quando decidir trocar:

1. Pare o serviço antigo: `docker stop local-opds-server`.
2. Neste projeto, ajuste a porta em `docker-compose.yml` de `8082:8082`/`PORT=8082`
   para `8081:8081`/`PORT=8081`.
3. Suba com `docker compose up -d --build`.

O Tailscale Funnel em `8443` aponta para `127.0.0.1:8081`, então nada mais muda.
O `.env` deste projeto é uma cópia do `.env` do Python; mantenha-os iguais se
alterar a senha.

## Desenvolvimento local (sem Docker)

```bash
export PATH="$HOME/.rustup/toolchains/1.100.1-x86_64-unknown-linux-gnu/bin:$PATH"
cargo build --release
PORT=8082 LIBRARY_PATH=/home/luizilha/Books SCAN_INTERVAL_SECONDS=5 \
  ./target/release/local-opds-server
```

Healthcheck usado pelo container:

```bash
PORT=8082 ./target/release/local-opds-server --healthcheck && echo ok
```

## Variáveis de ambiente

As mesmas do servidor Python:

| Variável | Padrão | Descrição |
|---|---|---|
| `LIBRARY_PATH` | `/home/luiz/Books` | Pasta da biblioteca (no container: `/books`) |
| `PORT` | `8081` | Porta HTTP |
| `SCAN_INTERVAL_SECONDS` | `5` | Intervalo mínimo da varredura (mínimo efetivo: 1s) |
| `COVER_CACHE_BYTES` | `33554432` | Limite do cache LRU de capas (32 MiB) |
| `OPDS_USERNAME` / `OPDS_PASSWORD` | vazio | Basic Auth; ativa só se ambos forem preenchidos |
| `WEB_DIR` | `./web` ou pasta do executável | Diretório dos arquivos da interface web |

## Funcionalidades mantidas

- Catálogo OPDS: `/opds`, `/opds/books`, `/opds/recent`, `/opds/authors`,
  `/opds/author/<id>`, `/opds/tags`, `/opds/tag/<id>`, `/opds/search`,
  `/opds/search.xml`.
- API JSON: `/api/books`, `/api/authors`, `/api/tags`, `/api/stats`.
- Capas em `/cover/<id>` (embutida ou SVG gerada) com cache LRU em memória.
- Download em `/book/<id>/<formato>` com `Range`/`206`/`416`, `HEAD` e
  `Content-Disposition`.
- Scanner em background com detecção de arquivo ainda em cópia, remoção,
  atualização e sidecar `.opds-metadata.json` (mesma regra de validade por
  tamanho/mtime).
- Metadados: EPUB (container.xml + OPF, com fallback regex para XML inválido),
  PDF (título/autor via `lopdf`), CBZ (primeira imagem em ordem natural), FB2
  (título, autores, gêneros e capa base64), fallback por nome de arquivo.
- Busca sem acento/maiúsculas, IDs SHA-1, UUID v5, datas ISO iguais às do Python.
- Basic Auth com comparação em tempo constante, `OPTIONS`, `robots.txt`,
  headers de segurança e `X-Forwarded-Proto`/`Host` para montar URLs absolutas.

## Testes de paridade

Com os dois servidores no ar (`8081` Python e `8082` Rust):

```bash
python3 tests/compare_endpoints.py
```

O script compara status, headers e corpo de todas as rotas (catálogo, API,
estáticos, capas, downloads, `Range`, `HEAD`, erros e busca), ignorando apenas
os `<updated>` gerados a cada resposta.
