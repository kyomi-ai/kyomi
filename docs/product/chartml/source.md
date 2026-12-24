---
layout: doc
title: "ChartML: Data Sources"
description: "ChartML source component — query, inline data, MCP tool calls, multi-source charts, cache configuration, and datasource slug usage."
---

# Data Sources

The `data:` block defines where chart data comes from. ChartML supports database queries, inline data, named reusable sources, and multi-source charts that combine data from different databases.

---

## Source Component

Define reusable data sources that multiple charts can reference:

```yaml
type: source
version: 1
name: quarterly_sales
datasource: "production-postgres"
query: |
  SELECT region, SUM(revenue) as revenue
  FROM sales.transactions
  GROUP BY region
cache:
  ttl: 12h
```

**Properties:**

| Property | Required | Description |
|----------|----------|-------------|
| `name` | Yes | Unique identifier for referencing this source |
| `datasource` | Preferred | Datasource slug from Settings → Datasources |
| `provider` | Alternative | Provider type (bigquery, postgres, clickhouse, etc.) |
| `query` | For SQL providers | SQL query string |
| `rows` | For inline | Array of data objects |
| `cache.ttl` | No | Cache duration (e.g., `30s`, `5m`, `6h`, `24h`, `7d`) |
| `cache.autoRefresh` | No | Auto-refresh when TTL expires (default: false) |

---

## Datasource Selection

### Named Slug (Preferred)

Use the slug configured in Settings → Datasources:

```yaml
data:
  datasource: "production-postgres"
  query: |
    SELECT region, SUM(revenue) as total
    FROM sales.transactions
    GROUP BY region
  cache:
    ttl: 6h
```

Slugs are lowercase alphanumeric with hyphens (e.g., `production-postgres`, `analytics-bq`).

### Provider Shorthand

Auto-resolves when your workspace has only one datasource of that type:

```yaml
data:
  provider: bigquery
  query: |
    SELECT region, SUM(revenue) as total
    FROM `project.dataset.sales`
    GROUP BY region
```

**Resolution logic:**
- 1 match → use it
- 0 matches → error "No {provider} datasource configured"
- 2+ matches → error "Multiple {provider} datasources — please specify datasource slug"

---

## Inline Data Source

For static data or examples:

```yaml
type: source
version: 1
name: sample_data
provider: inline
rows:
  - region: "US"
    revenue: 15000
    customers: 120
  - region: "EU"
    revenue: 12000
    customers: 95
  - region: "APAC"
    revenue: 8000
    customers: 67
```

---

## Chart-Level Data

Charts can define data inline instead of referencing a named source:

### Option 1: Reference a Named Source

```yaml
data: quarterly_sales    # String reference to a named Source
```

### Option 2: Inline Query

```yaml
data:
  datasource: "production-postgres"
  query: |
    SELECT region, SUM(revenue) as total
    FROM sales.transactions
    GROUP BY region
  cache:
    ttl: 6h
```

### Option 3: Inline Data Rows

```yaml
data:
  provider: inline
  rows:
    - month: "Jan"
      sales: 1200
    - month: "Feb"
      sales: 1350
```

---

## MCP Data Source

Read a chart's data from a tool on one of the workspace's MCP connections:

```yaml
data:
  mcp: issue-tracker          # the connection's slug
  tool: list_issues           # a tool on that server
  arguments:                  # optional, passed to the tool as written
    state: open
  result:
    format: records
    path: issues
  cache:
    ttl: 1h
```

| Property | Required | Description |
|----------|----------|-------------|
| `mcp` | Yes | Slug of an MCP connection in your workspace |
| `tool` | Yes | Name of the tool to call |
| `arguments` | No | JSON object of arguments for the tool |
| `result` | Yes | How to read the tool's response as a table |
| `cache` | No | As for any other source |

`mcp` cannot be combined with `datasource`, `query`, `url` or `rows`. Dashboard parameters
written as `{{name}}` are substituted into `arguments` as they are into queries.

### The `result` block

| `format` | What the tool returns | `path` |
|----------|-----------------------|--------|
| `records` | An array of objects | Optional dot-separated keys to the array |
| `columns_rows` | An object with `columns` and `rows` (an array of arrays) | Optional dot-separated keys to that object |
| `csv` | Text with a header row | Not allowed |

A response that does not match its declared format fails the chart.

Kyomi draws the rows the server returned. It does not page through further results, and it
does not understand a server's own markers for a shortened response, so ask the tool for
everything the chart needs through its `arguments`.

### Name tools that only read

A chart calls its tool again for each viewer and on every refresh. Name tools that read
data, never ones that create, change or delete anything.

### Signing in

Each viewer's chart calls the tool with the sign-in that connection uses: their own for a
private connection, the workspace's for a shared one. A viewer who still has to sign in
sees "Sign in to ..." (or "An admin must sign in to ...") on that chart only; the rest of
the dashboard is drawn as usual.

An MCP source can be a named source, so it can be joined with a database query in
`transform.sql`. In the chart builder, a chart that reads from MCP is edited as ChartML.

---

## Named Data Sources (Multi-Source Charts)

Combine data from multiple databases by providing named keys under `data:`. Each named source is fetched independently and made available as a DuckDB table in the `transform.sql` stage.

```yaml
type: chart
version: 1
title: "Actuals vs Forecast"
data:
  actuals:
    datasource: "production-postgres"
    query: |
      SELECT month, revenue
      FROM sales.monthly_revenue
      WHERE year = 2025
  forecasts:
    datasource: "analytics-clickhouse"
    query: |
      SELECT month, predicted_revenue, upper_bound, lower_bound
      FROM forecasts.monthly_predictions
      WHERE year = 2025

transform:
  sql: |
    SELECT
      a.month,
      a.revenue as actual,
      f.predicted_revenue as forecast,
      f.upper_bound,
      f.lower_bound
    FROM actuals a
    JOIN forecasts f USING (month)
    ORDER BY a.month

visualize:
  type: line
  columns: month
  rows:
    - field: actual
      label: "Actual Revenue"
    - field: forecast
      label: "Forecast"
      lineStyle: dashed
  axes:
    rows:
      format: "$,.0f"
```

**Rules:**
- Source names cannot be reserved words: `datasource`, `provider`, `rows`, `url`
- A source named `mcp` must be a source description, not a string
- Use each source's name as its table name in `transform.sql`, with no braces
- Multiple named sources **require** `transform.sql` to join or combine them
- `cache:` goes inside each named source, not at the top level

---

## Cache Configuration

Control how long query results are cached:

```yaml
cache:
  ttl: 6h               # Time-to-live
  autoRefresh: true      # Auto-refresh when TTL expires
```

**TTL format:** `<number><unit>` where unit is `s` (seconds), `m` (minutes), `h` (hours), `d` (days).

Examples: `30s`, `5m`, `6h`, `24h`, `1d`, `7d`

**Auto-refresh** requires the datasource admin to allow it (to prevent unexpected costs on pay-per-query sources).
