# amlog

Incident history for Prometheus Alertmanager. Receives Alertmanager webhooks, stores alert episodes in SQLite, and serves a filterable read API and CSV export.

## Features

- Stores firing and resolved alert episodes with full labels and annotations in SQLite.
- Filterable read API with `grouped` and chronological `stream` views. Supports OR (`|`), negation (`!`), and arbitrary `label.*` / `annotation.*` queries.
- CSV export with dynamic label/annotation columns and spreadsheet formula escaping.
- Embedded Web UI at `/` with a visual filter builder, autocomplete, history paging, stream view, and CSV export.
- Background reconciler that closes stale incidents while keeping silenced and inhibited alerts open.
- Optional Bearer token authentication for webhook ingestion and read endpoints.

## Quick Start

```sh
DATABASE_URL="sqlite://./incidents.db?mode=rwc" \
ALERTMANAGER_URL=http://localhost:9093 \
cargo run --release
```

Listens on `0.0.0.0:12000`. Alertmanager webhook URL: `http://<host>:12000/api/webhook`.

```sh
cargo build --release
cargo test
```

## Environment Variables

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `DATABASE_URL` | Yes | - | SQLite URL, e.g. `sqlite://./incidents.db?mode=rwc`. |
| `ALERTMANAGER_URL` | Yes | - | Alertmanager base URL, no trailing slash (`ALERTMANAGER_HOST` accepted as fallback). |
| `SERVER_HOST` | No | `0.0.0.0` | Bind address. |
| `SERVER_PORT` | No | `12000` | Bind port. |
| `WEBHOOK_AUTH_TOKEN` | No | unset | Bearer token required on `POST /api/webhook`. Unset = no auth. |
| `API_AUTH_TOKEN` | No | unset | Bearer token required on `/api/incidents/*`, `/api/metadata/*`, and `/metrics`. Unset = no auth. |
| `RECONCILE_INTERVAL_SECS` | No | `60` | Reconciler sweep interval. |
| `RECONCILE_GRACE_PERIOD_SECS` | No | `180` | Minimum age since `last_seen_at` before auto-resolving. |
| `RUST_LOG` | No | `info,amlog=debug` | Tracing filter. |

Tokens are whitespace-trimmed; empty values count as unset.

## Docker

```sh
docker build -t amlog .

docker run -d --name amlog \
  -p 12000:12000 \
  -e DATABASE_URL="sqlite:///app/data/incidents.db?mode=rwc" \
  -e ALERTMANAGER_URL=http://<alertmanager-host>:9093 \
  -e WEBHOOK_AUTH_TOKEN=<token> \
  -v amlog-data:/app/data \
  amlog
```

The image is distroless (no shell or `curl`). Use the built-in healthcheck probe (exits `0` on `200 OK`, else `1`):

```sh
docker exec amlog amlog --healthcheck
```

## Alertmanager Integration

```yaml
route:
  receiver: amlog

receivers:
  - name: amlog
    webhook_configs:
      - url: 'http://<amlog-host>:12000/api/webhook'
        send_resolved: true
        http_config:
          authorization:
            type: Bearer
            credentials: '<WEBHOOK_AUTH_TOKEN>'
```

- `send_resolved: true` is required so resolved webhooks close incidents immediately. Otherwise they close only via the reconciler.
- Omit `http_config` if `WEBHOOK_AUTH_TOKEN` is unset.

## Reconciler

Runs every `RECONCILE_INTERVAL_SECS` (first sweep 15 s after boot) and queries Alertmanager's active alerts with `silenced=true&inhibited=true&unprocessed=true`.

- Closes any `FIRING` incident missing from Alertmanager's active set once `last_seen_at` is older than `RECONCILE_GRACE_PERIOD_SECS`. Sets `resolved_by = "RECONCILER"` and `ends_at` to the sweep time.
- Silenced and inhibited alerts stay open.
- Failed sweeps change nothing.

## HTTP API

Responses are JSON with `status` (`success` or `error`), except CSV export and `/metrics`. When configured, send `Authorization: Bearer <token>`: `WEBHOOK_AUTH_TOKEN` for `/api/webhook`, `API_AUTH_TOKEN` for `/api/incidents/*`, `/api/metadata/*`, and `/metrics`. Examples assume `BASE=http://localhost:12000`.

### `GET /healthz`

Unauthenticated DB liveness check (`SELECT 1`). Returns `200` (`{"status":"ok"}`) or `500`.

### Web UI

`GET /` serves the embedded UI without auth; assets live at `/assets/app.js`, `/assets/query.js`, and `/assets/style.css`. All API calls still need `API_AUTH_TOKEN`, so on the first `401` the UI asks for the token and stores it in `localStorage`. The filter bar builds the same query parameters as the read API.

### `GET /api/metadata/keys`

Returns the filterable columns plus distinct label and annotation keys:

```json
{"keys":["alertname","instance","job","state","resolved_by","label.severity","annotation.summary"]}
```

- `state=FIRING` ignores `from`/`to`.
- Otherwise `from` defaults to `now - 7d` and `to` to `now`; `state=RESOLVED` narrows the same window.

### `GET /api/metadata/values`

Returns distinct values for one key:

```json
{"key":"label.severity","values":["critical","info","warning"]}
```

| Parameter | Description |
| --- | --- |
| `key` | Required. `alertname`, `instance`, `job`, `state`, `resolved_by`, `label.<k>`, or `annotation.<k>`. |
| `q` | Optional substring filter; ASCII case-insensitive. |
| `limit` | Clamped to `1..200`, default `50`. |
| `state`, `from`, `to` | Same window rule as `/api/metadata/keys`. |

### `POST /api/webhook`

Ingests an Alertmanager v4 webhook payload (2 MiB limit). All alerts in a payload are applied in one transaction.

- Matches `status` case-insensitively. `firing` opens or refreshes an episode, `resolved` closes it, other values are ignored.
- Computes fingerprints locally from labels (FNV-1a).
- Missing or zero `endsAt` (`0001-01-01T00:00:00Z`) defaults to the current time.
- A duplicate `resolved` updates the existing episode, so repeats are idempotent. A newer `firing` `startsAt` closes any older open episode for that fingerprint.

```sh
curl -s -X POST $BASE/api/webhook \
  -H "Content-Type: application/json" \
  -d '{
    "status": "firing",
    "alerts": [
      {
        "status": "firing",
        "labels": {
          "alertname": "HostDown",
          "instance": "h1",
          "job": "node"
        },
        "annotations": {},
        "startsAt": "2026-12-01T10:00:00Z",
        "endsAt": "0001-01-01T00:00:00Z"
      }
    ]
  }'
```

### `GET /api/incidents/active`

Returns currently `FIRING` incidents ordered by `starts_at` descending. No pagination.

```sh
curl -s $BASE/api/incidents/active
```

### `GET /api/incidents/history`

Queries incident history. Default `view=grouped`.

| Parameter | Type | Description |
| --- | --- | --- |
| `view` | `grouped` or `stream` | Default `grouped`. Any other value returns `400`. |
| `from`, `to` | epoch seconds | Inclusive time bounds. Applies to `starts_at` in `grouped`, and to the event timestamp in `stream`. |
| `limit` | integer | Clamped to `1..1000`. Default `1000`. |
| `offset` | integer | Default `0`. |
| `alertname`, `instance`, `job`, `state`, `resolved_by` | string | Attribute filters (see Filter Syntax). |
| `label.<key>`, `annotation.<key>` | string | Label and annotation filters (see Filter Syntax). |

- **`grouped`**: one row per incident with `id`, `fingerprint`, `alertname`, `instance`, `job`, `state`, `starts_at`, `last_seen_at`, `ends_at`, `duration_seconds`, `resolved_by`, `labels`, and `annotations`.
- **`stream`**: individual `FIRING` (at `starts_at`) and `RESOLVED` (at `ends_at`) events, ordered by `timestamp` descending. On ties, `RESOLVED` comes before `FIRING`.

```sh
curl -s "$BASE/api/incidents/history?label.branch=Jakarta&state=RESOLVED&limit=50"
curl -s "$BASE/api/incidents/history?view=stream&from=1796314000&to=1796320000&limit=100"
```

### `GET /api/incidents/count`

Returns `{"status":"success","count":N}` using the same filters as `grouped` history.

```sh
curl -s "$BASE/api/incidents/count?state=RESOLVED"
```

### `GET /api/incidents/export/csv`

Streams `text/csv` as `incidents_export_<unix>.csv`, using the same filters as `grouped` history. At most `100000` rows per request. If the export reaches that cap, the response carries `X-Truncated: true`; use `limit` and `offset` to page past it.

- Extra columns: pass comma-separated keys with `labels=k1,k2` and `annotations=k1,k2`. Both parameters may repeat.
- Cells starting with `=`, `+`, `-`, `@`, tab, or CR are prefixed with `'` to block formula injection.

```sh
curl -s -o incidents.csv "$BASE/api/incidents/export/csv?state=RESOLVED&labels=branch,severity&annotations=summary&limit=500"
```

### `GET /metrics`

Prometheus metrics in OpenMetrics text format. Requires Bearer `API_AUTH_TOKEN` when set, same as `/api/incidents/*`.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `amlog_webhook_requests_total` | counter | `code` (HTTP status) | Webhook requests, including 401 and 4xx rejections |
| `amlog_webhook_alerts_processed_total` | counter | `action`: `firing`, `resolved`, `skipped`, `ignored` | Alerts in committed webhook payloads |
| `amlog_reconciler_sweeps_total` | counter | `status`: `success`, `error` | Reconciler sweeps |
| `amlog_reconciler_zombies_resolved_total` | counter | | Stale FIRING incidents closed by the reconciler |
| `amlog_reconciler_last_success_timestamp_seconds` | gauge | | Unix time of the last successful sweep (`0` before the first) |
| `amlog_incidents` | gauge | `state`: `FIRING`, `RESOLVED` | Incident rows in the database, read at scrape time |

Scrape config:

```yaml
scrape_configs:
  - job_name: amlog
    metrics_path: /metrics
    static_configs:
      - targets: ["amlog:12000"]
    authorization:
      credentials: "<API_AUTH_TOKEN>"   # remove this block if API_AUTH_TOKEN is unset
```

Example alert for a stalled reconciler (the `> 0` guard skips the period before the first sweep):

```promql
amlog_reconciler_last_success_timestamp_seconds > 0
  and (time() - amlog_reconciler_last_success_timestamp_seconds > 300)
```

## Filter Syntax

Applies to `history`, `count`, and `export/csv`.

- **Exact match:** `?alertname=HostDown`
- **OR:** repeat the key (`?job=node&job=blackbox`) or separate values with `|` (`?job=node|blackbox`). If a value literally contains `|`, repeat the key.
- **Negation:** prefix with `!` (`?state=!RESOLVED` or `?label.branch=!Bandung|Jakarta`). Also matches `NULL` rows.
- **Labels and annotations:** `?label.<key>=val` and `?annotation.<key>=val`. Keys must match `[A-Za-z_][A-Za-z0-9_]*`.

## License

This project is licensed under the [MIT License](LICENSE).
