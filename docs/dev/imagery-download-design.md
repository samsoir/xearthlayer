# Imagery Downloads and Providers

**Status:** Implemented. HTTP/2 imagery (#504, #506) and the connect limit
(#353) shipped in 0.5.2. The Metrics section replaces the archived
[Network Statistics](archive/network-stats.md), which described code removed in
v0.3.0.

## Scope

This document follows one chunk request from the task that wants it to the
provider's server and back, and says why each step is the way it is. It covers
both executor lanes: demand (tiles X-Plane is waiting for) and prefetch.

```
DownloadChunksTask              tasks/download_chunks.rs
  │  one per tile: 256 chunks, each from the chunk disk cache or the network
  │  an HTTP permit per chunk, attempts, backoff, hedging, cancellation
  ▼
AsyncProviderAdapter            executor/adapters/provider.rs
  │  the executor's ChunkProvider; map_provider_error decides retries
  ▼
AsyncProviderType               provider/factory.rs
  │  the configured provider: builds the tile URL, holds credentials
  ▼
MultiplexedClient               provider/multiplexed/
  │  one route per host: probe, then HTTP/1.1 or HTTP/2
  ▼
reqwest clients                 provider/http.rs (imagery_builder)
     connect limit, timeouts, PING keepalive, gzip
```

Not covered here: what happens to the chunks afterwards (decode, assembly and
cache writes: [Cache Design](cache-design.md) and
[Chunk-Row Build](chunk-row-build-design.md)), how jobs and tasks are scheduled
([Job Executor](job-executor-design.md)), and package downloads, except where
they share a rule with imagery ([Package Manager](package-manager-design.md)).

## Providers

`provider.type` selects one provider for the session; `provider/catalog.rs`
`PROVIDERS` is the one list of accepted values.

| `provider.type` | Name | Credential | Host | Protocol (0.5.2) |
|---|---|---|---|---|
| `bing` | Bing Maps | none | `ecn.t0.tiles.virtualearth.net` | HTTP/2 |
| `apple` | Apple Maps | fetched automatically | `gspe11-ssl.ls.apple.com`, then `sat-cdn.apple-mapkit.com` | HTTP/2, then HTTP/1.1 |
| `go2` | Google GO2 | none | `mt0` to `mt3.google.com` | HTTP/2 |
| `arcgis` | ArcGIS | none | `server.arcgisonline.com` | HTTP/1.1 |
| `usgs` | USGS | none | `basemap.nationalmap.gov` | HTTP/2 |
| `google` | Google Maps | `provider.google_api_key` | `tile.googleapis.com` | HTTP/2 |
| `mapbox` | MapBox | `provider.mapbox_access_token` | `api.mapbox.com` | HTTP/2 |

The protocol column is what the servers answered when 0.5.2 was measured; the
client learns it again from each host's first answer every session (see
[HTTP/2](#http2-few-sockets-per-host)), so no code names a provider's protocol.

The service builds the provider once at start (`service/builder.rs`
`create_async_provider`): one `MultiplexedClient`, then
`AsyncProviderFactory::create`, which returns an `AsyncProviderType`, an enum
over the seven `AsyncProvider` implementations. Google and Apple fetch a
session or key while being created. Every download goes through an
`AsyncProvider`. The synchronous `Provider` trait, `ProviderFactory`,
`HttpClient` and `ReqwestClient` are legacy and have no production caller.

GO2 downloads over `https` since 0.5.2, because its servers offer HTTP/2 only
over TLS. The tiles are byte for byte the same as over `http`, so GO2 caches
stay valid (`tests/http2_real.rs` `go2_over_http_against_https` compares them).

Every imagery request carries the same Firefox User-Agent
(`DEFAULT_USER_AGENT`, `provider/http.rs`): some tile servers, Google's among
them, reject a request without one.

## A chunk download

A tile is 16 x 16 chunks of 256 x 256 pixels, at the tile's zoom plus 4
(`CHUNK_ZOOM_OFFSET`). `DownloadChunksTask` is a `Network` task: it holds one
permit of the lane's network pool for the whole tile and spawns one future per
chunk. Each chunk:

1. **Takes an HTTP permit** from its lane's semaphore
   (`DownloadConfig::http_semaphore`) and holds it to its last attempt,
   backoff included. Each lane has
   `DEFAULT_MAX_CONCURRENT_HTTP` (1024) permits scaled by `network.connections`:
   1024, 768, 512 or 256 at `max`, `high`, `medium` and `low`. The permits bound
   requests in flight across every tile of the lane, not per tile.
2. **Reads the chunk disk cache.** A hit is the chunk; no request is made.
3. **Makes attempts**, at most `executor.max_retries` (default 3; the name
   counts attempts, not retries). Each attempt is one request capped at
   `executor.request_timeout_secs` (default 10 s), hedged on the demand lane
   (see [Hedging](#hedging-491)).
4. **Checks the body.** A 200 response whose header is not that of a 256 x 256
   JPEG or PNG (`tasks/chunk_image.rs` `check_header`, #388, no pixels decoded)
   is a failed, retryable attempt and is never cached: an error page from a
   proxy, CDN or captive portal is retried like a transport error.
5. **Backs off** after a failed attempt that may be retried: 100 ms x 2^n after
   attempt n, so 200 ms, then 400 ms (`after_failure`).
6. **Is written to the chunk disk cache** once a downloaded body passes the
   check, in a spawned task, fire and forget (`spawn_cache_write`). A chunk that
   failed every attempt is not written, so the next request for the tile tries
   it again.

The results go to the build task as `ChunkResults`. What makes a tile whole, and
so cached, is the cache's rule (`TileChunks::is_whole`; see
[Cache Design](cache-design.md#write-path)).

## Errors and retries

Every provider client turns a failed request into a `ProviderError` the same
way (`provider/http.rs`):

- `status_error`: a non-success status is `HttpStatus { status, url }`, the
  status as a number, so callers match on the code and never on message text.
- `request_error`: a reqwest error is `Connect` when the host could not be
  reached (DNS, a refused or failed connection, `is_connect`), and `HttpError`
  otherwise (send, read, reset).

`executor/adapters/provider.rs` `map_provider_error` decides what each means
for the chunk:

| `ProviderError` | Chunk error | Attempts |
|---|---|---|
| `HttpError`, `Connect` | retryable | up to `max_retries` |
| `HttpStatus` 404 | permanent, marked no imagery | one |
| `HttpStatus`, any other status (5xx, 429, 400, 403, ...) | retryable | up to `max_retries` |
| `UnsupportedCoordinates`, `UnsupportedZoom`, `InvalidResponse`, `ProviderSpecific` | permanent | one |
| (an attempt past `request_timeout_secs`) | retryable | up to `max_retries` |

A 404 is permanent because every shipped provider answers 404 only for "no tile
here" (#301); token and session problems use other codes and stay retryable,
so a provider's own refresh gets its chance. Retrying a 404 could only spend
permits and backoff time when the pipeline is busiest.

A 404 is the only answer marked no imagery (`ChunkDownloadError::no_imagery`,
carried to `ChunkFailure::no_imagery`). Other permanent errors fail the chunk
without marking it. A tile missing only no-imagery chunks, open water mostly,
has all the imagery the provider has (`ChunkResults::has_all_available_imagery`),
is not counted incomplete (#523) and, once its other chunks decode, is cached
like a complete tile (#541).

## Hedging (#491)

A demand tile carries its deadline, the moment X-Plane stops waiting for it. An
attempt whose request is still running a third of the way to that deadline
(`hedge_delay(remaining)`, `HEDGE_DIVISOR` 3) gets a second request beside it,
if that leaves the hedge at least `MIN_HEDGE_WINDOW` (1 s); the hedge waits for
an HTTP permit, the first usable answer wins and only it is cached. A hedge is
not a retry: `max_retries` and `request_timeout_secs` still cap. Prefetch,
prewarm and manual requests carry no deadline and are never hedged. Why, and
the deadline's path from the FUSE handler, are in
[Job Executor: Admission Gate and Lanes](job-executor-design.md#admission-gate-and-lanes).

## Cancellation (#300)

A killed job (a FUSE timeout, an error policy, the executor's shutdown) cancels
its token. `download_all_chunks` watches it beside the chunk futures: on a
cancel it aborts every download still in flight and awaits them
(`JoinSet::shutdown`), so their HTTP permits are back in the pool before the
task reports `Cancelled`. A hedge is dropped with its chunk. Chunks already
downloaded keep their cache writes, which were spawned on their own, so a new
request for the tile reuses them. See
[Job Executor: Cancellation versus shutdown](job-executor-design.md#cancellation-versus-shutdown).

## Sockets: the connect limit (#353)

The HTTP permits bound requests, not sockets. Both lanes share one imagery
client, and on HTTP/1.1 its pool (hyper-util's legacy client) answers a request
by racing a checkout of an idle connection against opening a new one. When the
checkout wins, the connect it had started goes on in a background task, to be
pooled when it completes, and no permit covers it. While connects are quick
there are few, but once a router answers new connections late they pile up: a
flight at 256 permits per lane reached 26,790 sockets in SYN-SENT in four
seconds, and the router dropped the house off the internet.

So every imagery client's connector is wrapped in
`provider/connect_limit.rs` `ConnectLimitLayer`, one layer shared by all of
them: every connect, foreground or background, holds one of
`max_connecting(level)` permits (`DEFAULT_MAX_CONNECTING`, 1024 at `max`,
scaled by the level) until it is established or has failed, and gives up after
`DEFAULT_CONNECT_TIMEOUT_SECS` (5 s), its wait for a permit included. The
permit is taken inside the call, where reqwest's `connect_timeout` reaches it,
never in `poll_ready`. The connect timeout is asserted shorter than the default
request timeout, so a connect gives up before the chunk attempt waiting on it.
A client's sockets are then at most its requests in flight, its idle pool
(`pool_max_idle_per_host(level)`) and its connects opening.

`tests/connection_bound.rs` holds the client to that against a loopback server
that accepts slowly behind a short queue, so the kernel drops SYNs as a
struggling router does: 3,300 to 3,400 sockets in SYN-SENT without the limit,
the limit with it. It counts sockets from `/proc/net/tcp`, which the kernel
writes a page at a time, so one read can count a socket that closed early in
it and its replacement that opened late in it (270 and 283 SYN-SENT on the CI
runner at a limit of 256, #514); a peak counts only the sockets two
consecutive reads both see in the same state (`tests/support/sockets.rs`
`agreed`), which were all open at one instant.

## HTTP/2: few sockets per host

`provider/multiplexed/` `MultiplexedClient` carries a level's requests in
flight on as few sockets as each host allows. The level keeps meaning requests
in flight; HTTP/2 only changes how many sockets carry them.

**One route per host** (`route.rs` `HostRoute`, keyed by scheme, host and
port):

- **Probing.** A host's first request goes alone on a client that offers
  HTTP/2 and HTTP/1.1 by ALPN, and the host's other requests wait for its
  answer, so a cold burst never opens a socket per request before anyone knows
  whether the host speaks HTTP/2. A probe that fails, or whose request is
  cancelled, hands the probe to the next request.
- **HTTP/1.1.** One shared client, under the connect limit and idle pool
  above: one socket per request in flight.
- **HTTP/2.** HTTP/2-only reqwest clients by prior knowledge, each exactly one
  socket, each carrying up to `STREAMS_PER_CONNECTION` (100) requests, the
  lowest stream limit a provider advertised. A host gets at most
  `http2_connections_per_host` connections, `ceil(both lanes' permits / 100)`:
  6, 11, 16 and 21 at `low`, `medium`, `high` and `max`.

A new HTTP/2 connection opens when every live one, still opening or connected,
already carries 100 requests (`should_grow`), so a burst of N requests opens
ceil(N / 100) connections at once and never one per request. Waiting for
connections still opening instead left 1,536 requests on 4 connections, at 43%
of HTTP/1.1's throughput. The HTTP permits keep bounding requests while
sockets fall by about a hundred times: at `high`, 16 per host against 1,800 to
2,200 on HTTP/1.1 in real-provider runs.

**Failures.** Only transport errors and timeouts count against a connection;
any status, 404 or 503 alike, says it works (`outcome_of`).

| Rule | Constant | Effect |
|---|---|---|
| Three failed requests in a row on a connection | `FAILURES_TO_RETIRE` | the connection is retired and replaced at the next request |
| Three retirements in a row on a host | `RETIREMENTS_TO_REPROBE` | the host goes back to probing |
| A second fallback from HTTP/2 in a session | `FALLBACKS_TO_PIN` | the host stays on HTTP/1.1 until restart |

Any answer resets both counts. A retired connection is replaced one at a time,
and only while no live connection is still opening, so a host failing its
connections is not hammered with reconnects. The client never retries a
request: retries stay with the executor. Protocol decisions are logged at INFO
(`Imagery host protocol`), a reprobe and a pin at WARN.

**PING keepalive.** The executor drops an attempt after its own request timeout
(10 s by default), before reqwest's 30 s, so a request on a connection that has
gone silent ends unreported and the retirement rule never sees it; the
connection would be kept until the kernel gave up on it, about 15 minutes,
taking the next requests with it. So every imagery client sends an HTTP/2 PING
after `DEFAULT_HTTP2_KEEPALIVE_INTERVAL_SECS` (10 s) without traffic and closes
the connection when it goes unanswered for `DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_SECS`
(10 s). Its requests then fail and are reported, and the slot reconnects. PINGs
go out only while requests are in flight, never while idle. Adaptive flow
control grows each connection's window to the link's bandwidth times its delay.

**The Provider line.** `MultiplexedClient::protocol_reader` gives a
`ProtocolReader` (through `XEarthLayerService::imagery_protocol` and
`ServiceOrchestrator::imagery_protocol`), which the dashboard reads every tick.
The Input/Output pane's Provider line reads `bing (http/2)` while every host
that has answered is on HTTP/2, and the bare name otherwise (HTTP/1.1, or no
answer yet). A provider with several hosts drops the suffix when any one falls
back: GO2 has four. For Apple it shows the host in use
(`AsyncProviderType::protocol_reader`).

## Apple's two hosts (#506)

Apple has two tile hosts behind one shell, `AsyncAppleMapsProvider`, which
holds an `AppleTileClient` for each (`provider/apple/`):

- **gspe11** (`gspe11-ssl.ls.apple.com`, Apple's CDN, HTTP/2) is used first.
- **sat-cdn** (the MapKit JS host the bootstrap names, HTTP/1.1) takes over
  once gspe11 refuses (400, 403 or 410) a fresh key that sat-cdn accepts, or
  after gspe11 is unreachable three times in a row while sat-cdn serves the
  tile (`UNREACHABLE_BEFORE_FALLBACK`). Any other answer from gspe11 resets the
  count, and both hosts failing counts nothing.

A connect failure on gspe11 (`ProviderError::Connect`) also tries that tile on
sat-cdn. While on sat-cdn, gspe11 is tested again after 1, 2, 4, 8, 16, 32,
then 64 minutes (`selection.rs` `RETEST_LADDER`); a connect failure on a re-test
counts as a refusal and moves to the next rung. Timeouts and 5xx decide nothing:
the executor retries them.

Both hosts use one key. It comes from Apple's MapKit bootstrap, opened with a
token from DuckDuckGo's MapKit integration (`credentials.rs`), and is refreshed
at four fifths of its `expiresInSeconds` and on a 400, 403 or 410. A refresh
ahead of expiry that fails is tried again every 30 s while the key still works.

## Credentials in logs

Tile URLs can carry credentials: Google's `key` and `session`, Mapbox's
`access_token`, Apple's `accessKey`. Flight logs are attached to public issues,
so no credential may reach a log or an error's text (`provider/redact.rs`,
#475, found on the EGSS to KMEM flight).

- `CREDENTIAL_PARAMS` is the one list of credential query parameters, matched
  case-insensitively.
- `redact_url` replaces their values with `REDACTED` and keeps every other byte,
  so tile coordinates stay readable. `redact_error` does the same to the URL in
  a `reqwest::Error`, whose `Display` names it.
- Every log line and error that names a URL or a `reqwest::Error` goes through
  one of them first; `request_error` redacts before it classifies.
- `ProviderError::HttpStatus` keeps the URL as requested, because Apple reads
  its key back from it, but its `Display` and `Debug` redact it.
- Google's `parse_session_response` and Apple's `parse_bootstrap` report only
  where the JSON failed and the body's length, never the body, which can hold a
  token.
- The helpers are crate-private (`pub(crate) use` in `provider/mod.rs`).

A new provider that puts a credential in its URL:

1. adds the parameter to `CREDENTIAL_PARAMS`;
2. builds its errors with `status_error` and `request_error`;
3. passes any URL it logs through `redact_url`;
4. never puts a response body that can hold a credential into an error.

## Compression

Imagery clients accept gzip (`imagery_builder` `.gzip(true)`): Apple's gspe11
sends its JPEGs gzipped, and reqwest decodes the body by its
`Content-Encoding` before the chunk check sees it. Package part downloads never
do (`HttpDownloader::client_builder` `.no_gzip()`, and the publisher's checksum
client `UrlVerifier` the same), so a part's SHA-256 is always taken over the
published bytes. `tests/gzip_bodies.rs` checks both.

## Metrics

Download metrics go through the metrics system, never a separate statistics
object:

- **Events.** `DownloadChunksTask` reports each chunk's download through
  `MetricsClient`: `download_started`, `download_completed(bytes, duration_us)`
  (from the first attempt to the answer, retries and backoff included),
  `download_retried` per retry, `download_failed`, and `chunk_disk_cache_hit`
  or `chunk_disk_cache_miss` before it.
- **Totals.** The metrics daemon keeps `downloads_active`, `chunks_downloaded`,
  `chunks_failed`, `chunks_retried`, `bytes_downloaded` and `download_time_us`
  (`metrics/state.rs`), both lanes together, and samples the byte rate into a
  history and `peak_bytes_per_second`.
- **Dashboard.** The Input/Output pane's NETWORK column shows the data rate
  (with its sparkline), bytes downloaded, the Provider line (see
  [HTTP/2](#http2-few-sockets-per-host)) and the error rate,
  `chunks_failed` as a percentage of `chunks_downloaded` (not of all chunks
  attempted). The Scenery System pane's tile request error rate is a
  different figure, the share of X-Plane's tile requests that got the
  placeholder or a tile missing imagery (#523).
- **Flight log.** `Memory sample`, every 60 s, carries `chunks_ok` and
  `chunks_failed`. At start, `Network connections` logs the level, the demand
  lane's HTTP permits, the idle pool per host, `max_connecting`, the connect
  timeout and `http2_connections_per_host`. Per attempt, `Chunk download error`
  and `Chunk download timeout` are WARN, as is `Chunk download failed` per
  chunk; `Chunk download hedged` and `Chunk download won by its hedge` are
  DEBUG.

See [Memory Telemetry](memory-telemetry.md) for reading the `Memory sample`.

## Tests

| Test | Tier | What it holds |
|---|---|---|
| `tests/connection_bound.rs` | system | sockets stay bounded when the network slows (#353) |
| `tests/multiplexed_client.rs` | system | HTTP/2 hosts carry a level's requests on a few sockets; a server allowing fewer streams makes requests wait; connections the server ends are replaced one at a time; HTTP/1.1-only servers take the HTTP/1.1 route |
| `tests/package_http2.rs` | system | package parts share one HTTP/2 connection per host; a retry gets its own |
| `tests/gzip_bodies.rs` | system | imagery decodes gzip; packages keep the published bytes |
| `tests/http2_real.rs` | external | measurements against the real providers: old client against new, GO2's `http` against `https`, package parts over HTTP/1.1 against HTTP/2, Apple's two hosts |

The loopback tests use `tests/support/tls_server.rs`, an HTTPS server that
offers HTTP/2 and HTTP/1.1, or HTTP/1.1 only, and count sockets with
`tests/support/sockets.rs`. They run on Linux only (`/proc`). The tiers are
described in [Design Principles: Testing Strategy](design-principles.md#testing-strategy).

## Key files

| File | What it holds |
|---|---|
| `xearthlayer/src/tasks/download_chunks.rs` | `DownloadChunksTask`: permits, cache check, attempts, backoff, hedging, cancellation, metrics |
| `xearthlayer/src/tasks/chunk_image.rs` | What a usable chunk is (`check_header`) |
| `xearthlayer/src/executor/download_config.rs` | `DownloadConfig`, `DEFAULT_MAX_CONCURRENT_HTTP` |
| `xearthlayer/src/executor/adapters/provider.rs` | `AsyncProviderAdapter`, `map_provider_error` |
| `xearthlayer/src/executor/chunk_results.rs` | `ChunkResults`, `ChunkFailure::no_imagery`, `has_all_available_imagery` |
| `xearthlayer/src/provider/types.rs` | `ProviderError`, `AsyncProvider` (and the legacy `Provider`) |
| `xearthlayer/src/provider/catalog.rs` | `PROVIDERS`, the accepted `provider.type` values |
| `xearthlayer/src/provider/factory.rs` | `AsyncProviderFactory`, `AsyncProviderType` |
| `xearthlayer/src/provider/http.rs` | `imagery_builder`, `status_error`, `request_error`, the connection constants |
| `xearthlayer/src/provider/connect_limit.rs` | `ConnectLimitLayer` (#353) |
| `xearthlayer/src/provider/multiplexed/` | `MultiplexedClient`, `HostRoute`, `ReqwestFactory`, `ProtocolReader` |
| `xearthlayer/src/provider/apple/` | Apple's shell, host selection, credentials and tile clients (#506) |
| `xearthlayer/src/provider/redact.rs` | `CREDENTIAL_PARAMS`, `redact_url`, `redact_error` |
| `xearthlayer/src/service/builder.rs` | `create_async_provider`: the client, the provider and the protocol reader |
| `xearthlayer/src/manager/download/http.rs` | `HttpDownloader`, package parts (`no_gzip`, `for_retry`) |
| `xearthlayer/src/metrics/` | `MetricsClient`, the daemon, `Memory sample` |
