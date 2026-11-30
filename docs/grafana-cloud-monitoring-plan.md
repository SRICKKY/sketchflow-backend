# EC2 Backend Monitoring Implementation Plan

**Status:** Not started  
**Target:** `sketchflow-backend.service` on the production EC2 instance  
**Monitoring destination:** Grafana Cloud Free, using the existing Loki setup

## Goal

Monitor EC2 CPU, memory, disk, and network usage; monitor CPU and memory used
by the backend service; and track API traffic, latency, and errors. Keep Loki
for logs and send metrics to Grafana Cloud Metrics through the Alloy agent
already running on EC2.

Do not install a local Prometheus server or open new inbound ports for metrics.
Prefer a 30-second scrape interval and low-cardinality labels to limit resource
use and Grafana Cloud usage.

## Current-state notes

- Backend request logs include `handler_duration_ms`,
  `response_body_duration_ms`, `total_duration_ms`, and
  `response_bytes_observed`. `duration_ms` remains an alias for handler time;
  fully consumed responses emit `request_completed`, while incomplete response
  bodies emit `request_incomplete`. See
  [`src/request_logging.rs`](../src/request_logging.rs).
- The dashboard handler emits `dashboard_timing` stage measurements in
  [`src/routes/dashboard.rs`](../src/routes/dashboard.rs).
- The application uses `APP_ENV=production` to select structured JSON logs;
  verify the effective service environment before building Loki queries.
  `APP_ENV` defaults to `development` when not set.
- The EC2 deployment and service restart procedure is in
  [`manual-ec2-deployment.md`](./manual-ec2-deployment.md).
- On the last EC2 inspection, Alloy was running, the instance had about
  0.9 GiB RAM, and the root filesystem was 88% full. Recheck these values
  before rollout and keep the monitoring footprint small.

## Implementation checklist

### 0. Confirm the current deployment and baseline

- [ ] Confirm the Grafana account is Grafana Cloud and identify the correct
  stack and region.
- [ ] Record the Alloy version, service unit, config path, and current Loki
  pipeline without copying credentials into notes.
- [ ] Confirm Alloy is successfully sending logs to Loki.
- [ ] Check the effective `APP_ENV` of `sketchflow-backend.service`.
- [ ] Capture a baseline for CPU, available memory, root disk usage, backend
  process memory, and request latency.
- [ ] Identify the Loki labels used for backend journal entries.

**Exit criteria:** Existing Loki ingestion is healthy; the active Alloy config
and service environment are known; no secrets are recorded in this document.

### 1. Prepare Grafana Cloud Metrics credentials

- [ ] In the Grafana Cloud stack, obtain the Prometheus remote-write URL and
  metrics username/instance ID.
- [ ] Create a dedicated token with only the permissions required to write
  metrics.
- [ ] Store the token on EC2 in a root-managed file that Alloy can read.
  Do not put it in Git, this document, shell history, or application logs.
- [ ] Confirm outbound HTTPS (port 443) from EC2 is allowed. Do not expose
  Alloy, an exporter, or a metrics endpoint to the public internet.

**Exit criteria:** Credentials are available to Alloy on EC2, and the token
does not appear in the repository or service logs.

### 2. Add host metrics to the existing Alloy configuration

- [ ] Add Alloy's Unix/node exporter component to collect CPU, memory,
  filesystem, disk I/O, load, and network metrics.
- [ ] Scrape locally at a 30-second interval and forward to Grafana Cloud
  Metrics using remote write.
- [ ] Add stable labels such as environment, service, and instance. Do not use
  request IDs, user IDs, board IDs, or other per-request values as metric
  labels.
- [ ] Preserve the existing Loki configuration and Alloy data directory.
- [ ] Validate the merged Alloy configuration before restarting Alloy.
- [ ] Restart Alloy and verify its service status and remote-write health.
- [ ] Confirm metrics arrive in Grafana Cloud and that the expected EC2
  instance is identifiable.

**Exit criteria:** Grafana Explore shows fresh host metrics at the expected
scrape interval, while existing Loki ingestion continues to work.

### 3. Ensure production request logs are structured

- [ ] Verify `APP_ENV=production` is set in the effective systemd service
  environment. If it is missing, add it to the production environment file.
- [ ] Restart the backend using the procedure in
  [`manual-ec2-deployment.md`](./manual-ec2-deployment.md) and check the local
  `/health` endpoint.
- [ ] Confirm Loki receives structured `request_completed` and
  `request_incomplete` events with `endpoint`, `status`,
  `handler_duration_ms`, and `total_duration_ms`.
- [ ] Confirm `dashboard_timing` events are parseable and that request payloads
  are not being logged.

**Exit criteria:** LogQL can parse event fields reliably and the API remains
healthy after the restart.

### 4. Build the API performance dashboard from Loki

- [ ] Add panels for request rate, p50/p95/p99 latency by route, 5xx rate, and
  the count of requests by status.
- [ ] Add a dashboard latency panel using `dashboard_timing.total_ms`; add
  stage timings such as `auth_ms`, `billing_ms`, and `counts_queries_ms` when
  diagnosing slow dashboard requests.
- [ ] Replace the example Loki selector below with the actual backend label
  identified in step 0.
- [ ] Check that route labels use route templates rather than raw IDs or
  arbitrary URL values.

Example p95 request latency query:

```logql
quantile_over_time(
  0.95,
  {job="your-backend-job"} | json
  | event=~"request_completed|request_incomplete"
  | unwrap total_duration_ms | __error__="" [5m]
)
```

Example 5xx rate by route:

```logql
sum by (endpoint) (
  rate(
    {job="your-backend-job"} | json | status >= 500 [5m]
  )
)
```

**Exit criteria:** Panels show meaningful route-level latency and error trends
for real traffic, with no request or user identifiers used as labels.

### 5. Add backend-process CPU and memory metrics

Host metrics alone do not attribute CPU and memory to
`sketchflow-backend.service`. Confirm whether the initial dashboard needs
per-service attribution; if it does:

- [ ] Choose a local-only systemd cgroup or process exporter approach compatible
  with the current EC2 operating system and Alloy version.
- [ ] Restrict collection to the backend service/process and grant only the
  filesystem or procfs access required.
- [ ] Scrape the exporter locally through Alloy; do not expose its port publicly.
- [ ] Verify reported backend CPU and memory against systemd/cgroup readings.
- [ ] Measure the collector's memory and CPU overhead on the EC2 instance.

**Exit criteria:** Grafana shows separate backend-service CPU and memory
series, and the exporter has a small, measured resource footprint.

### 6. Configure alerts and test delivery

- [ ] Configure a Grafana contact point and confirm a test notification arrives.
- [ ] Add alerts for sustained high CPU, low available memory, and high root
  filesystem usage. Set thresholds from the measured baseline; the last known
  root-disk reading was already 88%.
- [ ] Add API alerts for elevated p95 latency and 5xx rate. Choose thresholds
  based on expected service behavior and avoid firing on low-volume noise.
- [ ] Add an alert for missing host metrics or missing backend request logs.
- [ ] Test alert evaluation and recovery using safe thresholds or a controlled
  test rule; do not stress production to trigger alerts.

**Exit criteria:** Alerts fire and recover as expected, and notifications reach
the configured contact point.

### 7. Rollout review and operations handoff

- [ ] Review Grafana Cloud usage/series limits and remove unnecessary
  collectors or labels.
- [ ] Confirm Alloy's local WAL/state remains within the disk budget and that
  journald retention is appropriate for the Loki forwarding setup.
- [ ] Document dashboard URLs, alert ownership, credential rotation, and the
  Alloy rollback procedure in the operational handoff.
- [ ] Recheck service health, request latency, memory, and root disk after
  rollout.

**Completion criteria:** Host and backend-service resource metrics, API
performance panels, and tested alerts are available in Grafana Cloud, while
Loki ingestion and the backend remain healthy.
