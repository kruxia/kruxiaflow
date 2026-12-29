# Changelog

All notable changes to Kruxia Flow are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- **A request refused with 401 says that its connection closes (#110).** The
  authentication middleware refuses a request without reading its body, and
  when the body had not arrived by then the server closed the connection
  after the 401 without saying so. A client that reuses connections kept it,
  sent its next request on it (its sign-in, as a rule) and got no answer:
  `Server disconnected without sending a response` in the Python SDK, at the
  moment a token expired. It was a race, seen once in that SDK's tests. A 401
  to a request that has a body now carries `Connection: close`, so the client
  opens a new connection for what it sends next. A refused request without a
  body keeps its connection, as does every request that is let in.

## [0.17.0] - 2026-12-28

### Added

- **API keys: a credential that a configuration file can hold (#101).** An
  access token lasts 24 hours and its holder renews it. A client that sends
  one fixed `Authorization` header cannot, so an MCP client configured with a
  token lost access a day later. `kruxiaflow api-key create --name <name>`
  prints a key (`kfk_...`) that is sent as the Bearer value and is accepted
  wherever an access token is: the REST API, the WebSocket endpoints and the
  MCP server. It works until `kruxiaflow api-key revoke --name <name>`, which
  holds from the next request, or until its `--expires-in-days`.
  `kruxiaflow api-key list` shows each key's name, status and dates. Only a
  key's SHA-256 is stored, so it is shown once. A request made with a key has
  the subject `api-key:<name>`; a key cannot create users. The commands write
  to the database directly and need `DATABASE_URL`. A new migration adds the
  `oauth_api_keys` table. See [API Keys](docs/api-reference.md#api-keys).

### Changed

- **Insecure dev mode is removed (#103).** No flag, variable or build of
  Kruxia Flow now lets a request in without a valid credential. The code that
  did was in every binary that was deployed, and one variable turned it on for
  the REST API, the WebSocket endpoints and the MCP server at once. Local
  development signs in as a deployment does: the quick start creates an API
  key, and the compose file generates the client secret (#101, #102).
  - **What is gone:** `--insecure-dev` and `--insecure-dev-allow-nonloopback`
    on `serve` and `api`; the `insecure-dev` principal, which could also
    create users; the `insecure_dev` field of `GET /health` and
    `GET /api/v1/info`, and the `insecure-dev` entry in the latter's
    `features`; the dashboard's badge; the two variables in
    `docker-compose.yml`; and the repository's `.mcp.json`, which had no
    credential.
  - **`KRUXIAFLOW_INSECURE_DEV` is ignored.** A server started with it set
    requires a credential like any other, so requests that sent none now get
    401. The command-line flags are refused as unknown arguments.
  - **Upgrading a quick start install:** create an API key and send it as the
    Bearer value, `docker compose exec -T kruxiaflow /kruxiaflow api-key
    create --name <name>`. See [Credentials](docs/quickstart.md#credentials).
    An MCP client's configuration needs the same header; see
    [MCP Server](docs/mcp-server.md#connecting).
  - **`kruxiaflow cost`** with no client credentials and no saved login now
    stops with a message, before sending a request.
  - **The MCP server** always authenticates. It used to start without
    authentication in this mode.
- **Rust worker SDK (`kruxiaflow-worker`): credentials are required (#103).**
  A worker could run with no client id and secret, for a server in insecure
  dev mode. This changes the crate's public API:
  - `WorkerApiClient::new(api_url)` is removed; use
    `WorkerApiClient::with_credentials(api_url, client_id, client_secret)`.
  - `WorkerApiClient::get_token` returns `Result<String, ClientError>`, not
    an `Option`.
  - `WorkerConfig::client_id` and `client_secret` are `String`, not
    `Option<String>`. `validate`, `from_env` and `Worker::build` answer
    `ConfigError::MissingCredentials` when either is empty; it replaces
    `ConfigError::PartialCredentials`.
  - `ClientError::AuthRequired` is removed. A 401 that survives a token
    refresh is `ClientError::Api { status: 401, .. }`, and refused
    credentials are `ClientError::Auth`, as before.
- **`docker-compose.yml` generates the client secret for each install (#102).**
  Its default was `kruxiaflow-local-dev-secret`, published in this repository,
  so every install that set no secret had a client anyone could sign in as,
  kept safe only by the port's bind to `127.0.0.1`. The `keygen` one-shot now
  writes a random secret to the keys volume on the first `up`, and the server
  reads it from `KRUXIAFLOW_CLIENT_SECRET_FILE`. A `KRUXIAFLOW_CLIENT_SECRET`
  you set is still used, in place of a generated one. Read the secret with
  `docker compose run --rm keygen 'cat /keys/client_secret'`; see
  [Credentials](docs/quickstart.md#credentials). **Upgrading:** an install
  that was seeded with the published secret gets the generated one at its
  first start with this file and this version's image, and the published
  secret stops working there. Use this file with `kruxia/kruxiaflow` 0.17.0
  or later: an older server leaves the client it finds as it is, and its
  built-in worker then cannot sign in.
- **Seeding a client makes its secret the one given (#102).**
  `kruxiaflow seed-client` and `kruxiaflow serve --seed-client` used to skip a
  client that existed, whatever its secret. A server started with a secret
  other than the stored one then ran no built-in worker (every poll was
  refused, and only the log said so), and the old secret went on working.
  Seeding now replaces the secret of a client that has another, logs a
  warning, and keeps the client's id. A client that has the secret given is
  left as it is. `--force` still deletes the client and creates it again.
  Access tokens issued before a secret is replaced stay valid until they
  expire.

## [0.16.1] - 2026-12-24

### Fixed

- **A pool larger than PostgreSQL allows is reported at startup (#68).**
  With its defaults, `kruxiaflow serve` may open 101 database connections (a
  pool of 100 and one for commit notifications) and `api` 201, against the 100
  that a default PostgreSQL accepts. Nothing showed until load made the pool
  grow; then PostgreSQL refused the connections past its limit and requests
  failed with `pool timed out while waiting for an open connection`. `serve`,
  `api`, `orchestrator` and `worker` now read the server's limits as they
  start (`max_connections` less the reserved connections, and the role's and
  the database's `CONNECTION LIMIT`) and log a warning that says how many
  connections the process can open, how many the server allows its role, and
  what to set `KRUXIAFLOW_DB_MAX_CONNECTIONS` to. The process starts as
  before; the defaults are unchanged.
- **The benchmark stack gives PostgreSQL room for the pools.**
  `benchmarks/docker-compose.yml` starts Kruxia Flow's PostgreSQL with
  `max_connections=300`, as the repository's `docker-compose.yml` does. A
  benchmark pass of 0.16.0 failed on the default of 100.
- **Ollama replies cut off at `max_tokens` report `MaxTokens` (#73).** The
  Ollama provider reported every finished reply as `Stop`. It now reads
  Ollama's `done_reason`, so a reply that hit `num_predict`
  (`done_reason: "length"`) has `finish_reason: MaxTokens`, the same as a
  truncated reply from Anthropic, OpenAI or Google. A workflow can check
  `{{ step.result.finish_reason }}` to catch a truncated rewrite or summary.
  Responses without `done_reason` (older Ollama versions) still count as
  `Stop`.

## [0.16.0] - 2026-12-23

### Added

- **The machine shop** (`machines/`, the `kruxiaflow-machine-shop` crate): small
  workflows inspired by physical machines, run against a real engine one at a
  time and all at once, with a scoreboard. Twenty-five machines, from a domino
  run, a prism and funnel and a railway switch to a bank vault, a pipe organ
  and a galley. Nineteen were built as traps for bugs that have since been
  fixed (#18, #19, #25 to #30, #32, #37, #38, #40 and #79); a trap is reported
  as known broken until its fix lands, and none carries the label now. The
  machines follow the rules for how a workflow ends: a run whose step fails
  ends `failed` with the steps that had not started `skipped`, and the three
  machines with a step conditioned on a failure (a dead man's switch, a
  jukebox and a pull-start mower) name their success in `settings.success`
  and end `completed`. A run can send signals: the runner waits for the step
  to be waiting, then signals it through the public API; an early or late
  signal must be refused, and a later signal to the same step waits for its
  next round. Machines can keep state across retries in the test's own
  database, through `{{SECRET.shop_db_url}}`. A trap can name several issues.
  A definition the engine rejects is reported as each of its runs' result,
  not a crash. In shop mode a run may take 30 seconds longer than its card's
  timeout, since every run starts at once and waits its turn in one engine. Each run writes a results file, and two prototype views of the
  results (the Stack and the Shop Floor) are written next to it, to open from
  disk.
- **The machine shop pulls the plug.** `MACHINE_SHOP_PLUG=on` gives every run
  a twin: partway through, the engine's in-process tasks are aborted (which
  drops their connections and rolls back their open transactions), the
  engine restarts on the same database, and the twin's outcome is compared
  with the uninterrupted run's: identical, different or hung. Each run also
  records a footprint (wall time, workflow events, event payload bytes,
  activity queue rows, and the engine's connections in bench mode) and a
  host label (`MACHINE_SHOP_HOST`, or `<os>/<arch>`), in results format
  `machine-shop-results/2`. Every card has an edge reading, and the Shop
  Floor shows the edge readings, footprints, hosts and plug outcomes.

### Changed

- **Model fallback moves past an empty reply**
  ([#74](https://github.com/kruxia/kruxiaflow/issues/74)). `llm_prompt` tried
  the next model in its list only when a provider returned an error; an empty
  `content` counted as success and was passed downstream. An empty or
  whitespace-only reply is now a failed attempt: the next model is tried, and
  when every model fails the activity fails with "returned an empty reply"
  and its retry settings apply. The common case is a thinking model whose
  reasoning used up `max_tokens`. Streaming steps are unchanged. See
  `docs/budget-configuration.md`, Example 5.
  - **Change of behaviour:** a step that used to complete with an empty
    result now fails once its retries are spent, and its workflow with it
    unless `settings.success` does not need the step.

## [0.15.2] - 2026-12-23

### Fixed

- **A worker's report is never recorded without its event**
  ([#55](https://github.com/kruxia/kruxiaflow/issues/55)). A completion or
  failure marked the activity's queue row, then published
  `ActivityCompleted` or `ActivityFailed` as a separate write. If the
  engine stopped between the two, the row was completed (or failed) with no
  event behind it: the claim timeout never ran the step again, and its
  workflow stayed `running` for good. Both now commit in one transaction,
  so a stop leaves the step running under its claim, to run again after the
  claim timeout. `ActivityWorkerService::new` no longer takes an event
  source.
- **An activity failed by its timeout is never recorded without its event**
  ([#85](https://github.com/kruxia/kruxiaflow/issues/85)). An activity that
  passed its timeout with no retries left was marked failed on its queue
  row, and `ActivityFailed` was then published as a separate write. If the
  engine stopped between the two, or the publish failed (it was only
  logged), the row was failed with no event: the sweep reads only running
  rows, so nothing found it again, and its workflow stayed `running` for
  good. The queue now writes the event in the transaction that marks the
  row, so a stop leaves the row running and past its timeout, and the next
  sweep fails it with its event.
  - **API:** `ActivityQueue::reclaim_stale_activities` writes the event of
    each activity it marks failed (`StaleActivityInfo::timed_out_event`); a
    caller publishes nothing for what it returns.
- **A signal is never taken without its event**
  ([#56](https://github.com/kruxia/kruxiaflow/issues/56)). Signaling a
  waiting step marked its wait signaled, then published `ActivitySignaled`
  as a separate write. If the engine stopped between the two, the wait
  stayed signaled with no event: the step waited for good, and every later
  signal was refused with "No waiting activity found". Both now commit in
  one transaction, so a stop leaves the wait open for the signal to be sent
  again. `deliver_signal` no longer takes an event source, and
  `SubscriptionService::release_signal`, which undid a mark after a failed
  publish, is gone.
- **A step's wait survives a restart**
  ([#54](https://github.com/kruxia/kruxiaflow/issues/54)). A step that begins
  to wait for a signal opens its subscription, then publishes
  `ActivityWaiting`. If the engine stopped between the two, the event that
  made the step ready was processed again on restart, opening the
  subscription failed with "already exists", and the step failed with
  `SIGNAL_SUBSCRIPTION_FAILED`. Since 0.15.0 that fails the workflow, unless
  its `settings.success` does not need the step. Opening the same round's
  wait again now finds the open one, and the step waits on it with its
  original timeout.

## [0.15.1] - 2026-12-23

### Fixed

- **`GET /api/v1/workflow_definitions/{name}` returns the definition's
  settings** ([#93](https://github.com/kruxia/kruxiaflow/issues/93)). The
  response left them out, so a definition deployed with a `timeout`,
  `max_retries`, a `budget` or a `success` setting read back as if it had
  none, and deploying what came back deployed a different workflow.
  - `settings` holds what the definition set, as it was deployed; a
    definition with no settings has no `settings` key.
  - Without `version` and `created_at`, which are the server's, the response
    is the definition: deploying it again answers `"unchanged": true`.
  - The MCP tool `get_workflow_definition` returns them too.

## [0.15.0] - 2026-12-23

### Added

- **A workflow can say what its success is: `settings.success`**
  ([#83](https://github.com/kruxia/kruxiaflow/issues/83)). It names the
  activities whose completion makes the workflow a success, as `all_of`
  (every one of them), `any_of` (at least one), or both:

  ```yaml
  settings:
    success:
      all_of: [deliver]
  ```

  - With it, the failure of an activity the setting does not need is not
    the workflow's failure. The workflow carries on, a step whose condition
    picks the failure (`{{ step.status == 'failed' }}`) runs, and the
    workflow ends `completed` if what the setting names completed. The
    failed activity stays `failed`, with its error, its events and its cost.
  - Until now a workflow in which any activity failed ended `failed`, also
    when it had routed round the failure and done what it was written to do.
  - A name that is not an activity of the workflow, an empty list, and a
    `success` with neither list are refused at deployment.

- **A workflow's files can be deleted**
  ([#64](https://github.com/kruxia/kruxiaflow/issues/64)). Until now no
  request removed a file, and nothing in the engine did either, so every
  file a workflow wrote stayed in storage for good.
  - `DELETE /api/v1/workflows/{workflow_id}/activities/{activity_key}/files/{filename}`
    removes one file: 204, or 404 if there is none.
  - `DELETE /api/v1/workflows/{workflow_id}/files` removes every file of
    the workflow and answers `{"workflow_id": ..., "deleted": n}`. The
    workflow, its events and its outputs are kept.
  - Kruxia Flow still removes no file itself. `docs/architecture.md`
    described a retention period, a background job and
    `KRUXIAFLOW_ARTIFACT_RETENTION_DAYS`; none of them existed, and the
    document now says so. Retention is in `docs/post-mvp.md`.

### Changed

- **A workflow fails at the moment its success can no longer be reached,
  and from then on nothing is scheduled**
  ([#83](https://github.com/kruxia/kruxiaflow/issues/83)). A failed workflow
  is done. Until now a failed activity did not stop its workflow: the
  activities that did not depend on it kept being scheduled, and the
  workflow was marked `failed` only once every activity had ended.
  - **Without `settings.success`,** the first activity to fail for good
    (its retries spent, or refused before it ran) fails the workflow.
  - **With it,** the workflow fails when an activity `all_of` names, or
    every activity `any_of` names, has failed or been skipped. That can
    happen with nothing failed, when a named activity is on a branch that
    was not taken; the workflow's error then names the activities that did
    not complete.
  - **As the workflow ends,** queue rows no worker has claimed are
    withdrawn, signal waits are closed, and every activity that had not
    started is marked `skipped`. A workflow that passes its timeout now
    marks them too; they used to stay `not_scheduled`.
  - **An activity a worker is already running** finishes, and what it
    reports is recorded. Nothing follows it.
  - **A definition with a dependency that can never apply is refused at
    deployment:** one whose condition holds only when its prerequisite
    failed, where that failure always fails the workflow. Without
    `settings.success` that is every `{{ step.status == 'failed' }}`
    dependency; with it, one whose prerequisite the setting needs. The
    check decides only what it can from the definition: a condition that
    reads nothing but the prerequisite's status.
  - The rules are stated in `docs/architecture.md`, "How a Workflow Ends",
    and are not to be changed by a fix or a feature.

- **A conditional dependency requires its prerequisite to have completed,
  unless a condition reads the prerequisite's status
  ([#78](https://github.com/kruxia/kruxiaflow/issues/78)).** A step on a
  conditional dependency no longer runs after its prerequisite failed or was
  skipped just because its conditions are true: a condition that reads only
  `INPUT`, such as `{{ INPUT.publish }}`, used to let `publish` run on a
  failed `render`'s missing result. Every conditional dependency now carries
  an implicit `<prerequisite>.status == 'completed'`, unless one of its own
  conditions reads that prerequisite's `status`. It is the rule GitHub
  Actions applies to `if:`.
  - **Change of behaviour:** a conditional dependency whose conditions don't
    read its prerequisite's status, when that prerequisite failed or was
    skipped. Its step used to run if the conditions were true, or fail with
    `TEMPLATE_ERROR` if they read a result that wasn't there. It is now
    not applicable, so the step is skipped unless another of its
    dependencies applies. A workflow that meant to run after a failure this
    way needs `{{ step.status == 'failed' }}` (or `!= 'completed'`) in the
    condition, and `settings.success` (#83, above).
  - **Unchanged:** conditions that read the status, such as
    `{{ step.status == 'failed' }}` and the loops guide's
    `{{ d_done.status == 'skipped' }}`; unconditional dependencies and loop
    back-edges, which already required `completed`; and the guard written
    out by hand, `{{ step.status == 'completed' and ... }}`.
  - "Reads the status" is decided from the condition's text, so it is fixed
    with the definition and needs no redeploy: a reference to
    `step.status` in an expression, through a filter or inside `{% if %}`.
    One reached by subscript (`step['status']`) or through a variable the
    template sets is not seen, and the prerequisite must then have
    completed. The check is made only for a prerequisite that failed or was
    skipped.
  - See `docs/conditional-branching.md`, "Routing on a failure or a skip".

- **The s3 storage provider deletes a file's object before its row.** It
  removed the row first, so an object the store refused to delete was left
  with nothing naming it, and no request could remove it. A refused delete
  now leaves the file listed, and the request can be sent again.

### Fixed

- **Given only the private signing key, the server accepts the tokens it
  issues** ([#63](https://github.com/kruxia/kruxiaflow/issues/63)). The help
  said the public key is "derived from private key if not provided". It was
  not: the server started, issued tokens, and answered `401` to every one of
  them. The public key is now taken from the private key, written as PKCS#8
  (`BEGIN PRIVATE KEY`) or PKCS#1 (`BEGIN RSA PRIVATE KEY`), so
  `KRUXIAFLOW_OAUTH_RSA_PUBLIC_KEY_PEM` can be left out.
  - **A public key that is not the private key's is refused when the server
    starts**, with a message that says so. Such a server also issued tokens
    it then refused. The keys are tried once at start: a token is signed and
    verified.
- **A step that picks up a budget refusal runs, and the workflow ends**
  ([#79](https://github.com/kruxia/kruxiaflow/issues/79)). When a budget
  refused an activity before it was scheduled, a dependent whose condition
  picked the failure (`"{{step.status == 'failed'}}"`) was never scheduled,
  and the workflow stayed `running` for good. The orchestrator set the
  refused activity failed in place, after it had chosen what to schedule,
  and no event followed to schedule the dependent. The same happened to an
  `llm_prompt` or `embedding` refused on its estimate, and to a step whose
  signal wait could not be opened.
  - These activities now fail through a terminal `ActivityFailed` event, as
    a worker's failure and a template error do, so everything that follows
    a failure follows these: the workflow fails, or, where
    `settings.success` lets it carry on (#83, above), a step whose condition
    picks the failure runs and the other dependents are skipped. Either
    way the workflow ends.
  - The event's `error_code` is `BUDGET_EXCEEDED` for a budget refusal and
    `SIGNAL_SUBSCRIPTION_FAILED` for a wait that could not be opened. The
    activity's error message is unchanged. Before, these failures had no
    event at all, and the activity no `completed_at`.

### Documentation

- **When a condition is evaluated, and what it needs to run after a failure
  (#77).** The model in `docs/conditional-branching.md` said a conditional
  edge is applicable when its prerequisite completed and its conditions
  hold, without saying how to route on a failure. The guide now states the
  rule decided in #78: an activity waits for every prerequisite to be
  terminal; a conditional edge also requires its prerequisite to have
  completed, unless one of its conditions reads that prerequisite's
  `status`. A new section, "Routing on a failure or a skip", covers routing
  on `failed` and `skipped`, the status guard still needed for another
  step's result and for `{% if %}` in parameters, and new rows in the
  pitfalls table.

### Upgrading

- **A workflow now fails when its first activity fails for good,** unless
  its definition says otherwise
  ([#83](https://github.com/kruxia/kruxiaflow/issues/83)).
  - **A definition that routes round a failure**
    (`{{ step.status == 'failed' }}`) is refused when it is deployed again.
    Name what its success is: `settings: {success: {all_of: [...]}}`. A
    version already deployed still runs, but its workflows fail at the first
    failure and the step on the failure branch does not run.
  - **A definition with independent branches** used to finish the other
    branches after one had failed, and then end `failed`. They are no
    longer scheduled. If they should run whatever happens to the first,
    name what must complete in `settings.success`.
  - **A step that ran after a failure to record or announce it** no longer
    runs, unless the definition names it as its success. Read the
    workflow's status instead, or list the failed ones
    (`GET /api/v1/workflows?status=failed`).
  - **Activities of a failed or timed-out workflow that never started** are
    now `skipped`, not `not_scheduled`.

- **A server whose public key is not its private key's no longer starts.**
  Until now it started and refused every token it issued. Give the private
  key's own public key (`openssl rsa -in private.pem -pubout`), or leave
  `KRUXIAFLOW_OAUTH_RSA_PUBLIC_KEY_PEM` out. A server given the matching
  pair, as the Docker Compose file and the deployment guides give it, is
  not affected.

## [0.14.0] - 2026-12-22

### Changed

- **A definition with a key that does not exist is refused**
  ([#87](https://github.com/kruxia/kruxiaflow/issues/87)). A key that
  Kruxia Flow does not have was dropped when the definition was read, and
  the definition accepted: `max_retries: 0` on an activity that must not be
  repeated was tried four times, `timeout` written for `timeout_seconds` set
  no timeout, and a misspelt `depends_on` left its activity with no
  dependency. Deploying such a definition now answers `422` with a sentence
  that names the key and the keys that exist, under the place it was found
  (`activity.<key>.settings`):
  `Unknown key 'timeout' in an activity's settings. The keys it can have
  are: timeout_seconds, retry, budget, ...`.
  - **Nothing in a definition is ignored any more**, except inside an
    activity's `parameters`, which are the activity's own. The check covers
    the definition's top level, each activity, each entry of `depends_on`
    and `dependency_of`, each output, the workflow's and the activities'
    `settings`, and the maps inside them (`retry`, `budget`,
    `wait_for_signal`, `streaming`).
  - **A definition has no `description`.** One at the top level was never
    kept or returned, and is refused like any other key: make it a comment.
    The examples and the documentation had one in most definitions; they are
    comments now.
  - **`streaming` under an activity's `settings` is refused.** It is set on
    the activity (`streaming: true` beside `settings`). Under `settings` it
    was accepted and overwritten, so it never turned streaming on.
  - `is_loop_activity` and `is_back_edge`, which a definition taken from
    the API carries, are still accepted and computed again. Its `version`
    and `created_at` are refused: the server gives them.
  - It is checked where a definition is deployed (the REST API and the MCP
    server's `deploy_workflow` and `validate_workflow`). Definitions already
    stored are not read again and keep working.
  - **API:** `WorkflowDefinition::from_yaml` and `from_json` return these
    errors with validation's own, in `ValidationError::MultipleErrors`.

### Fixed

- **`max_retries` in a workflow's settings does what it says**
  ([#87](https://github.com/kruxia/kruxiaflow/issues/87)). It was accepted,
  stored and never read. It is now the number of times an activity that has
  no `retry` of its own is tried again after it fails retryably: `0` is one
  try and no more. The delay between tries is the default one (2 s doubling,
  at most 300 s). An activity's own `settings.retry` still decides for that
  activity, and a workflow without `max_retries` keeps the server's default
  (`KRUXIAFLOW_QUEUE_DEFAULT_MAX_RETRIES`, 3: four tries in all).
  - An activity cannot have `max_retries`: write
    `retry: {max_attempts: N}`, which counts every try, the first included.
  - **API:** `WorkflowDefinition::retry_policy_for`. An activity that takes
    the workflow's `max_retries` is queued with the `settings.retry` that
    results, so a worker sees it in the activity's `settings`.
- **The documentation's definitions use keys that exist.** The poll
  response in `docs/api-reference.md` had `"timeout"` and `"max_retries"`,
  which no activity has, and its deploy request had a dependency and an
  output that did not parse. The README's caching example had `cache` as a
  map: it is `true`, with the lifetime in `cache_ttl`. Two definitions in
  `docs/architecture.md` were written in a syntax from before the first
  release.
- **A schedule's day of the week is read as crontab reads it**
  ([#86](https://github.com/kruxia/kruxiaflow/issues/86)). The documentation
  says a schedule's `cron` is standard 5-field crontab, but the last field
  was read with the days numbered from 1 for Sunday: `15 3 * * 1` ran on
  Sunday, `1-5` from Sunday to Thursday, `7` on Saturday, and `0` was
  refused. In a 5-field expression 0 and 7 are now Sunday and 1 to 6 Monday
  to Saturday, in single values, lists, ranges (`5-7` is Friday to Sunday)
  and ranges with a step. A number above 7 is refused, as before.
  - Names (`MON`, `mon-fri`) were read correctly and are unchanged.
  - A 6-field expression (leading seconds), or a 7-field one, is unchanged:
    it is read as the `cron` crate reads it, with 1 for Sunday and 7 for
    Saturday. `docs/api-reference.md` now has both numberings side by side.

### Upgrading

- **Definitions that were accepted can now be refused.** Before deploying a
  definition again, remove or correct every key the `422` names. The usual
  cases, none of which had any effect before:
  - a top-level `description`: make it a comment. Most definitions copied
    from the examples have one;
  - `timeout` for `timeout_seconds` on an activity;
  - `max_retries` on an activity: use `retry: {max_attempts: N}`;
  - `streaming` or `iteration_scoped` under `settings`: both belong on the
    activity. The Python SDK (0.4.1) writes them under `settings`, so a
    definition built with either set is refused until the SDK is
    corrected;
  - `version` and `created_at` in a definition taken from
    `GET /api/v1/workflow_definitions/{name}`.

  A service that deploys its definitions when it starts will fail there
  until they are corrected. Definitions already stored are not affected.
- **A workflow whose settings have `max_retries` starts to follow it** for
  activities scheduled after the upgrade: with `max_retries: 0` an activity
  without `retry` is tried once where it was tried four times, and with a
  number above 3 it is tried more often than before.
- **A 5-field schedule with a numbered day of the week moves to the day
  crontab gives it**, one day later than it has been running: a schedule
  written as `1-5` ran from Sunday to Thursday and now runs from Monday to
  Friday. Nothing needs to be done for a schedule that was written for
  crontab. One that was written to suit the old reading (`2-6` for
  weekdays) has to be changed: `PATCH /api/v1/schedules/{id}` with the
  `cron` it should have, best of all with names (`MON-FRI`).
- **Stored schedules follow at once.** When the scheduler starts, it works
  out again the next run of every enabled cron schedule that is not yet due,
  and logs each one it moves. A schedule that is already due at that moment
  runs once, as an overdue schedule does.

## [0.13.0] - 2026-12-03

### Added

- **A workflow can be cancelled.**
  `POST /api/v1/workflows/{workflow_id}/cancel`, with an optional
  `{"reason": "..."}`, ends a workflow that has not ended. Its status becomes
  `cancelled`, a new status, and its `error_message`
  `Workflow cancelled[: reason]`.
  - Nothing more is scheduled. Queued activities no worker has claimed are
    withdrawn, open signal waits are closed, and activities that had not
    started become `skipped`.
  - **Activities that are already running are not interrupted.** They finish
    on their own, and their outputs and cost are recorded. One that fails
    afterwards is not retried, and one whose worker never reports is failed
    when its timeout passes.
  - The request answers `202` with `"outcome": "requested"`: the orchestrator
    applies it in order with the workflow's other events, normally within
    milliseconds. A workflow that has completed or failed answers `409`, one
    already cancelled `200`, and one that completes before the request is
    applied keeps its status.
  - A cancelled workflow releases its `unique_key`, as a failed one does.
  - The MCP server has the `cancel_workflow` tool again, on the same service.
  - A new event type, `WorkflowCancelled`, on the event stream and the
    WebSocket filter. Migrations `20261202000002` (the `cancelled` status
    and the event type) and `20261202000003` (the `unique_key` index).
  - **API:** `WorkflowStatus::Cancelled`, `WorkflowStatus::is_terminal`,
    `WorkflowEventType::WorkflowCancelled`,
    `WorkflowService::cancel_workflow`. Code that matches on the status or
    the event type exhaustively needs the new arm.
- **A wait for a signal can have no timeout**
  ([#70](https://github.com/kruxia/kruxiaflow/issues/70)).
  `wait_for_signal.timeout_seconds` is now optional. Without it the wait
  lasts until a signal with its `event_name` arrives: nothing expires it, and
  it holds across restarts as a timed wait does. `hold_early`, `{{SIGNAL}}`
  and loops work with it unchanged. A definition no longer has to state a
  limit nobody chose.
  - `on_timeout` without `timeout_seconds` is refused at deployment, with a
    message that says so: it would describe a timeout the wait doesn't have.
  - Migration `20261202000001` makes
    `activity_event_subscriptions.timeout_at` nullable; NULL is a wait with no
    timeout. Its down migration gives such waits a deadline 100 years after
    they began.
  - The `ActivityWaiting` event carries `"timeout_seconds": null` and
    `"on_timeout": null` for such a wait.
  - **API:** `WaitForSignalSettings::timeout_seconds` and
    `NewSubscription::timeout_seconds` are `Option<u64>`, and
    `ActivitySubscription::timeout_at` is `Option<DateTime<Utc>>`. In the
    REST API's definition schema, `timeout_seconds` and `on_timeout` are
    optional, and both are absent for a wait with no timeout.

### Changed

- **A budgeted step whose budget is already reached fails instead of
  starting to wait for a signal.** The budget was checked only when the wait
  ended.
- **A workflow that ends closes the signal waits it still has open.** A wait
  left open by a workflow that failed around it (its `settings.timeout`)
  stayed until it timed out, and a signal sent meanwhile was
  answered `"signaled": true` although nothing could run. The wait is now
  removed when the workflow completes or fails, and the signal is refused
  with `workflow_ended`.

### Fixed

- **No new attempt of an activity runs once its workflow has ended.** A
  workflow failed from outside its activities (its `settings.timeout`)
  left its running activities alone, but one that then failed
  retryably was retried, and one whose worker stopped reporting was requeued
  when its timeout passed. Both are now final for a workflow that has
  completed, failed or been cancelled.
- **A workflow's budget stops activities run by any worker, not only the
  built-in LLM activities**
  ([#62](https://github.com/kruxia/kruxiaflow/issues/62)). The
  only budget check ran for `llm_prompt` and `embedding`. An external
  worker's reported cost was recorded and counted in the workflow's total,
  but nothing compared it with a limit, so a workflow of external activities
  completed however far over its budget it was.
  - **A budget stops the activities that may spend**, the *budgeted* ones:
    `llm_prompt` and `embedding`, and every activity run by a worker other
    than `std`, with nothing added to the definition. A worker of your own
    can report a cost for anything it runs, and the engine cannot tell in
    advance whether it will. The `std` worker's other activities cost
    nothing and are never refused for budget.
  - **`settings.budget` on an activity changes that for the one activity**,
    and its `limit` is now optional: `budget: {action: continue}` exempts a
    step of your own worker that spends nothing, and `budget: {}` makes a
    `std` activity budgeted (a call to a paid API, say).
  - **Before a budgeted activity is scheduled**, and before a retry of it
    runs, the cost recorded so far is compared with the limits: the
    workflow's cost with the workflow's limit, the activity's own cost with
    its `settings.budget.limit`. Once a limit is reached under `abort` the
    activity is not queued: it fails with
    `Budget exceeded before execution: ...`, a zero-cost `abort` row records
    the refusal, and a requeued retry is withdrawn. A limit is reached when
    the cost equals or passes it.
  - **The rest of the workflow is not affected.** Steps that depend on the
    refused activity are skipped as for any failed activity; steps that do
    not depend on it run, and an activity that is not budgeted is never
    refused, whatever has been spent. Spending the budget does not fail the
    workflow by itself.
  - An activity already queued or running is not stopped: the check is made
    when an activity is scheduled.
  - `activity_costs.budget_exceeded` is now set on the cost rows that reach
    a budget, under either action. It was always `false`.
  - **To use it with your own workers**, report cost on `/complete` and
    `/fail`. A workflow-level budget alone stops them.
  - **API:** `BudgetSettings::limit` is `Option<Decimal>` and
    `BudgetSettings::action` is `Option<BudgetAction>` (always `Some` when
    there is a limit; a budget without a limit and without an action follows
    the workflow's). In the REST API's definition schema both are optional.
- **A budget limit given only at submission is enforced.** With
  `budget_limit_usd` on the MCP server's `submit_workflow` and no
  `settings.budget` in the definition there was no action to apply, so the
  limit was recorded and never enforced, for LLM activities included. The
  action now defaults to `abort`, as it does inside `settings.budget`.

### Upgrading

- **Run the migrations before starting the new version**, as usual: a wait
  with no timeout cannot be stored until `timeout_at` is nullable, and a
  workflow cannot be cancelled until the status exists.
- **Clients that read a workflow's status must expect `cancelled`**, and
  event consumers `WorkflowCancelled`. An older process cannot read either,
  so upgrade every process before cancelling a workflow. PostgreSQL cannot
  remove an enum value: the down migration turns cancelled workflows into
  failed ones and deletes their `WorkflowCancelled` events, and the values
  stay in their types.
- **Workflows can now fail on budget where they completed before**: under a
  workflow budget or a budget of their own, activities run by a worker other
  than `std` are refused once the budget is spent, as are `std` activities
  that have `settings.budget` (both were recorded and never enforced), and a
  limit given only at submission is enforced (it never was, for any
  activity). Use `action: continue` on the workflow's budget to record
  without enforcing, or `settings: {budget: {action: continue}}` on a step
  of your own worker that must run whatever has been spent. The `std`
  worker's activities other than `llm_prompt` and `embedding`, without
  `settings.budget`, behave as before.

## [0.12.6] - 2026-11-23

### Changed

- **Commit notifications come from the application, not from triggers.**
  Two triggers sent a `NOTIFY` from inside every transaction that wrote an
  event or a claimable activity. PostgreSQL makes the commits of notifying
  transactions take turns on one database-wide lock, held through each
  commit's WAL flush, so under load those commits queued behind one another.
  In a 3,000-workflow run of the High-Concurrency workload, about 6 commits
  were waiting for that lock at any moment (up to 38), and an event waited
  17–25 ms on average before the orchestrator began to handle it.
  Migration `20261123000001` drops both triggers. Each process now announces
  its own writes once they commit (`Announcer`, `core/src/events/wake.rs`):
  its own consumers are woken in memory, and one sender task per process
  sends the other processes a single `pg_notify` for everything announced
  since its last send, on its own connection with `synchronous_commit = off`.
  The wake is still only a hint, and every consumer still polls on its timer.
  - **Measured against 0.12.5** (one host, `serve` or separate `api`,
    `orchestrator` and `worker` processes alike): no commit waits for the
    NOTIFY lock any more. The orchestrator's reaction under the
    High-Concurrency load fell from about 30 ms to 3 ms. Throughput rose by
    about 20% on Parallel-10 (81 to 97 workflows/s), 15% on
    High-Concurrency-3 (about 295 to 345) and 5–15% with several clients
    at once. Sequential-5 and the latency of a lone workflow are unchanged.
  - **Writes by anything but the application wake nobody.** A row inserted
    by hand is picked up on the consumers' poll timers (up to 5 s idle).
  - **A duplicate publish no longer wakes**: it inserts nothing.
  - **API:** `EventSource::announcer()` (default `Announcer::none()`);
    `PostgresQueue`, `PostgresEventSource` and `WorkflowService` take one
    with `with_announcer`, and `run_scheduler` takes one. Without it they
    announce nothing.

### Fixed

- **The worker no longer sends a heartbeat the moment an activity starts.**
  Its heartbeat timer fired at once, before the first interval, so every
  activity with a timeout over 60 s cost an extra heartbeat request and
  queue update, most of them arriving after a short activity had already
  finished. The first heartbeat is now due one interval after the claim,
  which already set the deadline. The Python SDK already waited.

### Upgrading

- **During a rolling upgrade, older processes wake nobody.** Once the
  migration has run, a process of an earlier version writes without
  notifying, and its rows are found on the poll timers (up to 5 s idle)
  until it is replaced. The notifications keep their channels and payloads,
  so older processes are still woken by the new ones.
- **`serve`, `api` and `orchestrator` open one more connection, the
  announcer's**, outside their pools (`application_name =
  kruxiaflow-announcer`), next to their LISTEN connection (both only with
  `KRUXIAFLOW_EVENT_WAKE=notify`, the default). Size the pools so that their
  sum plus two per such process stays below PostgreSQL's `max_connections`
  (minus its reserved connections): `serve`'s default pool of 100 already
  exceeded the default `max_connections` of 100, and under load the last
  connections are refused (`sorry, too many clients already`) and requests
  fail with a pool timeout.

## [0.12.5] - 2026-11-22

### Added

- **A guide to signal waits** (`docs/signals.md`, #36). `wait_for_signal`
  had no reference in `docs/`. The new page covers the setting
  (`event_name`, `timeout_seconds`, `on_timeout`, `hold_early`), what a waiting step and
  its workflow look like, the signal endpoint and its responses, using the
  signal's data through `{{SIGNAL}}` (including templates that work when it
  is `null`), timeouts, waits inside loops, and known limits. Every example on
  the page was run against a local server. It is linked from the
  README's approval-gate section, whose example now names a worker and an
  activity (without them the step never ran after its signal), from the API
  reference, and from the book's table of contents. The API reference now
  lists the `waiting` and `skipped` activity statuses.
### Fixed

- **`INPUT` in a condition is the workflow input.** Conditions read `INPUT`
  from `state_data`, which submission leaves empty, so every `INPUT.*` in a
  `depends_on` condition was undefined: it failed the workflow, or with a
  `default(...)` silently ignored the submitted value. Conditions now see
  the submitted input, as parameter templates do.
- **`{{activity_key.iteration}}` resolves.** The rounds an activity has
  completed were tracked but not in the template context, so a parameter or
  condition using them failed with "undefined value". An output named
  `iteration` still takes precedence.
- **Example 08a runs.** It failed scheduling its first activity. Besides the
  two fixes above, its conditions were two templates joined by `<`/`>=`,
  which render to a non-empty string and so were always true (the loop ran
  to `iteration_limit`), and its email body used `{{fetch_page[*].result}}`,
  which is not template syntax. The conditions are now single expressions,
  and the body uses `{{fetch_page.response}}`, the array of every round's
  response (`http_request`'s output is `response`, not `result`, which the
  example also declared). A new test runs the example through the
  orchestrator. Its last step is now an `echo` that returns the page count
  and every page's response, so the example needs no mail service.
- **`delay` and `scheduled_for` apply to every round of a loop.** They
  applied only to a loop step's first round: the scheduling code treated a
  later round as a retry and skipped the setting, so a "rate-limited" loop
  such as example 08a delayed its first request and ran the rest back to
  back. Each round is now delayed. A retry is unchanged: the queue
  reschedules it with the retry backoff.
- **`{{ACTIVITY.*}}` resolves.** `ACTIVITY.iteration`,
  `ACTIVITY.accumulated_cost_usd` and `ACTIVITY.remaining_budget_usd` were
  documented but never set, so any template using them failed with
  "undefined value" (#32). `ACTIVITY` is now the activity whose templates
  are being resolved: its parameters, `delay` and `scheduled_for`, and the
  conditions on its own `depends_on`.
- **`{{SIGNAL.*}}` resolves** (#37). The data a signal carries was never put
  in the template context, and parameters were resolved before the activity
  started waiting, so an activity using `{{SIGNAL.*}}` failed with
  "undefined value" before it could wait. Its templates are now resolved when
  its wait ends, with `SIGNAL` set to the signal's `data`, or `null` when it
  carried none or the wait timed out with `on_timeout: continue`. A budget
  check for a waiting activity happens then too, not when the wait begins.
- **Examples 06a and 09b can be submitted.** They failed to parse. 06a's
  `cache:` was a map (`enabled`, `ttl_seconds`, `key`), but `cache` is a
  boolean with the TTL in `cache_ttl`; it is now `cache: true` and
  `cache_ttl: 86400`. The cache key can't be configured: it is a hash of the
  activity name and all of its resolved parameters, which covers the model and
  prompt the old `key` listed. Its header no longer says caching falls back
  to in-memory: without `KRUXIAFLOW_CACHE_PROVIDER=redis`, caching is off.
  Its log step no longer reads `result.cache_hit`, which `llm_prompt` doesn't
  return (a cache hit shows only in the activity's metadata): it bound NULL
  into the log table's `NOT NULL` `cache_hit` column, so the step failed on
  every run. The `cache_hit` column is gone. 09b's budget `action: warn` is
  now `continue`, which doesn't stop the step before it runs; the LLM worker
  still skips models over the limit.
- **Example 07b's conditions and templates are valid.** Its conditions were
  two templates joined by an operator, or by `OR` outside a template, so they
  rendered to a non-empty string and were always true. It also used `[*]`,
  which is not template syntax, outputs `llm_prompt` doesn't produce
  (`results`, `sufficient`, `reason`, `gaps`, file outputs), and per-step cost
  fields templates can't read. The conditions are now single expressions on
  the start of the evaluation's reply (any case) and
  `{{search_information.iteration}}`, tested against sample replies; every
  round's results are read from the iteration-scoped `result` array, and the
  loop's budget-based exit is gone: `settings.budget` still fails an activity
  over its budget. `{{ACTIVITY.remaining_budget_usd}}` in its prompt resolves
  with #32's fix.
- **Every example is parsed by the test suite.** A new test parses and
  validates each file in `examples/`, so an example the engine can't accept
  fails the build.
- **The MCP activity catalog and authoring guide match the engine.** Both are
  hand-written, had drifted from the activities and the parser, and agents
  copy them verbatim. Because activity settings ignore unknown keys, several
  of the mistakes produced settings that silently did nothing:
  - **Settings:** `timeout` (the key is `timeout_seconds`), retry
    `backoff_base_secs` / `backoff_max_secs` (`base_seconds` / `max_seconds`),
    and `delay_secs` (`delay: 60s`). Budget `action: skip` is now
    `abort` / `continue`.
  - **Examples that didn't parse:** `wait_for_signal` used `signal_name` and
    `timeout`; the parser requires `event_name` and `timeout_seconds`.
  - **Conditions:** examples without `{{ }}`, which are always true.
  - **Template variables:** `{{WORKFLOW.name}}` and `{{WORKFLOW.submitted_at}}`
    (only `id` and `status` exist), and output paths such as
    `{{fetch.response}}` for `{{fetch.response.body}}`, and `rows` for
    `result.rows`.
  - **Activity parameters and outputs:** 17 parameter and output names across
    `http_request`, `llm_prompt`, `embedding`, `postgres_query`,
    `postgres_transaction`, `email_send` and `echo` (for example `system` for
    `system_prompt`, `database_url` for `db_url`, `body` / `html` for
    `text_body` / `html_body`). Entries now carry each activity's
    `output_shape`.
  - **`script`:** documented with parameters `code`, `globals` and
    `timeout` and outputs `stdout` / `stderr`, on worker `python`. The Python
    worker's activity takes `script` and `inputs`, returns `result` (the
    script's `OUTPUT`), and runs on `py-std`. The catalog listed worker
    pools `py-data`, `py-ml` and `py-nlp`, which the SDK doesn't build; it
    now lists `py-std` and `py-sys`.
  - **Silently ineffective fields:** `streaming` under settings (the
    orchestrator overwrites it with the activity-level `streaming`), and the
    activity field `output_definitions` (the YAML key is `outputs`).
  - **The approval example** never processed low-value requests: they
    skipped the approval step, and the skip cascaded to processing. It now
    has a direct path for low-value requests.
  - **Output and parameter descriptions:** `postgres_query` returns `rows` or
    `rows_affected`, never both (`rows` also for `WITH` and `… RETURNING`); embeddings on a server are always in
    `embeddings_file`; `download_to_file` is kept as a workflow file only when
    declared in `outputs`; http `headers` and `query` take string values;
    `iteration_limit` stops a loop rather than failing it.
  - **Signals:** the guide's `wait_for_signal` section now covers
    `hold_early`, the `on_timeout` default, and waiting again in each round
    of a loop. The guide lists `SIGNAL` among the template sources.
  - **README:** the approval-gate example had no `activity_name`, so it did
    not parse.
  - **CI now lints and tests the MCP server.** Its code is behind the
    optional `mcp-server` feature, which no CI job compiled, so none of its
    tests ran in CI. A new `MCP server` job runs clippy and its tests with
    the feature, against a PostgreSQL service for its database tests.
  - **Guard against further drift:** new tests validate every guide example
    with the workflow parser (including that no settings key is dropped, and
    that conditions are templates), check the `WORKFLOW` variables, and pin
    the catalog's parameter and output names to the activities', in both
    directions. Guide examples may use only real activity fields and each
    activity's real parameters, must give its required parameters, and the
    approval example is run through the
    orchestrator's readiness evaluation for both kinds of request.
- **A step after a loop runs after the loop's last round (#40).** A step
  that depends on a loop step without being part of the loop ran as soon as
  that step first completed: with no condition, after the loop's first
  round, on that round's output, and never again. Now it waits while a step
  of that loop is still running or about to start another round, and runs
  (or is skipped) once the loop has ended, on its last round. A loop running
  elsewhere in the workflow doesn't hold it back.
  - **Loops in sequence:** a loop whose way in is a step of an earlier loop
    now starts once that loop has ended, condition or not. It used to start
    after the earlier loop's first round and run alongside it.
  - **Conditions on a step after a loop** are decided by the last round: a
    condition that held after an earlier round but not after the last no
    longer runs the step.
- **A loop whose way in is closed is skipped (#38).** The first time a loop
  was reached, its back-edge (the head's dependency on itself, or on the
  loop's last step) counted although that step hadn't run. A loop behind a
  false condition ran anyway, to its `iteration_limit`, and a loop behind a
  skipped step stayed `not_scheduled`, so the workflow stayed `running`
  forever. Now the loop's dependencies from outside it decide its first
  round, like any other step's: a false condition, or an unconditional
  dependency on a skipped step, skips the loop, and the skip cascades to what
  follows. Later rounds follow the back-edge as before, and a loop with no
  dependency outside it still starts with the workflow.
  - **Loops in sequence:** a loop whose way in is a condition on an earlier
    loop's step now waits for that loop to end before it's skipped, like a
    step after a loop (#27); it starts only once that loop has ended (#40).
- **A join of parallel branches inside a loop waits for every branch of the
  round (#28).** With a loop split into branches of different lengths that
  join again, the join ran as soon as the short branch finished, on the long
  branch's output from the previous round, and then again. A completed loop
  activity now also waits while anything upstream of it in the same loop is
  still running or about to run. A branch whose condition is false that round
  doesn't hold the join back, and steps of another loop never hold back a
  step inside this one (a loop after a loop waits for it to end, #40).
- **A loop's exit step runs when a later round exits (#27).** A step after a
  loop, conditional on a loop step (such as "finish when the check passes"),
  was skipped for good when its condition was false in the first round, and
  the workflow completed without it. It now waits while the loop runs, and is
  skipped only once the loop has ended without satisfying it.
- **A step that runs because another was skipped now runs (#25).** A branch
  such as `conditions: ["{{ maybe.status == 'skipped' }}"]` became ready only
  after `maybe` was skipped, but skips were applied after scheduling and
  publish no event, so nothing scheduled it and the workflow stayed `running`
  forever. Scheduling and skipping now repeat until a pass skips nothing.

### Changed

- **The CI pipeline (`main-ci.yml`) overlaps its slow jobs.** The tests
  (including the MCP server job) now start alongside clippy and rustfmt
  instead of waiting for them, on pull requests as on every other run. Release
  binaries and the per-platform Docker builds likewise start alongside the
  Rust checks. The two publish steps, the Docker manifest-list merge (which
  applies the image tags) and the crates.io publish, run alongside each other
  once the checks and every build have passed. Nothing publishes on a failed
  check or a failed build: until then the builds have produced only run
  artifacts and untagged image digests.
  The Docker workflow is split into `docker-build.yml` and `docker-merge.yml`
  so the merge can be gated separately.
- **`ACTIVITY` costs are numbers.** `accumulated_cost_usd` and
  `remaining_budget_usd` were strings such as `"7.50"`, which compare greater
  than every number, so `{{ACTIVITY.accumulated_cost_usd < 5}}` was always
  false. With no `settings.budget` on the activity, `remaining_budget_usd`
  is `null` rather than `"0.00"`, which read as an exhausted budget.

## [0.12.4] - 2026-11-21

### Added

- **A wait can hold a signal that arrives early
  ([#42](https://github.com/kruxia/kruxiaflow/issues/42)).** A signal sent
  while its activity was not waiting was refused and dropped, so a sender a
  moment early, or one signaling a loop that was busy with the previous
  round, lost its signal. `wait_for_signal: {hold_early: true}` keeps such a
  signal and delivers it, oldest first, when the activity next waits: the
  activity then runs with that signal's data without waiting, and its
  `ActivitySignaled` event carries `"held": true`. The signal endpoint
  answers `"held": true`. An activity holds up to 100 signals per
  event name, and signals still held when the workflow ends are discarded.
  Migration `20261121000001` adds the `held_signals` table.
- **A refused signal says why.** The signal endpoint's answer has `held` and,
  when the signal was neither delivered nor held, a `reason`: `not_waiting`
  (the same signal can succeed later), `unknown_workflow`, `unknown_activity`,
  `workflow_ended` or `hold_limit`. The MCP `send_workflow_signal` result
  has `held`, `held_activities` and, on refusal, `reasons`.

### Fixed

- **The MCP `send_workflow_signal` tool delivers signals the way the REST
  endpoint does** ([#39](https://github.com/kruxia/kruxiaflow/issues/39)). It
  published the caller's `data` as the whole `ActivitySignaled` payload, so
  the data never reached the step (`{{SIGNAL.*}}` was null) and keys in it
  were read as event fields: `{"on_timeout": "skip"}` skipped the step. A
  failed publish was reported as success, although nothing else delivers the
  signal. The REST endpoint and the tool now share one function,
  `deliver_signal`, which validates the request, marks the subscription and
  publishes `{"event_name", "signal_data"}`. When the publish fails it
  reopens the wait and returns an error, so the signal can be retried and
  the timeout still applies. The tool's result now has `"signaled": true/false`, drops the
  per-activity `event_published` flag, and its description no longer claims
  REST has a workflow-level signal.
- **A signal wait takes one signal, with or without `data`.** A wait
  recorded "signaled" by storing the signal's `data`, so a signal sent
  without `data` left it looking unsignaled until the orchestrator took it.
  Meanwhile a second signal was answered `"signaled": true` while its data
  was dropped, and the expiry checker could still time the wait out: with
  `on_timeout: fail`, a step whose signal arrived before the deadline
  failed with `SIGNAL_TIMEOUT`. A signal was also accepted after its wait
  had timed out. Migration `20261119000002` adds
  `activity_event_subscriptions.signaled_at` (backfilled for rows signaled
  with data); a signal now needs a wait that is neither signaled nor
  expired, and the expiry checker skips signaled waits. If the signal's
  event fails to publish, the API reopens the wait before answering 500, so
  a retry is accepted and the timeout still applies. The MCP tools
  `send_workflow_signal` and `list_waiting_workflows` use the same test.

## [0.12.3] - 2026-11-21

### Fixed

- **A template error fails the activity whose template is bad (#19).**
  - **Before:** when an activity's parameters (or `delay` / `scheduled_for`)
    referenced an undefined value, the error surfaced while processing the
    upstream activity's completion. That event was retried five times and
    dropped as poison, the upstream activity was marked failed although it had
    succeeded, the activity with the bad template never ran or failed, and the
    workflow stayed `running` indefinitely.
  - **Now:** that activity fails with
    `TEMPLATE_ERROR: Failed to resolve templates in activity <key>: …` (for
    `delay` / `scheduled_for`, `TEMPLATE_ERROR: Failed to resolve delay
    template for activity <key>: …` and similar), through a terminal
    `ActivityFailed` like any other failure. Its `status == 'failed'`
    branches run, its other dependents are skipped, and the workflow fails.
  - **Conditions too:** a `conditions:` template on a dependency that can't
    be evaluated fails the activity that carries it in the same way, instead
    of poisoning the upstream completion. That includes a condition that only
    becomes evaluable when its dependency is skipped, such as a condition on
    a skipped step's result. A condition is evaluated only once every
    dependency of its activity is terminal, so a condition that reads a
    sibling dependency doesn't fail when that sibling completes last.
  - **Retries too:** an LLM activity's retry resolves its parameters again
    for the budget check. If they no longer resolve (a secret removed, for
    example), the queued retry is cancelled and the activity fails with
    `TEMPLATE_ERROR`, instead of poisoning the failure event.
  - **No misleading event:** no `ActivityScheduled` is recorded for an
    activity that failed this way, since it was never queued.
- **Skipped activities cascade (#19).** Skipping was a single pass over the
  state, so in a chain after a failed or skipped activity only the first
  dependent was skipped and the rest stayed `not_scheduled`, which kept the
  workflow from ever completing. Skipping now repeats until nothing changes.
- **Loop steps run once per round, on new input (#18).** In a two-step loop
  (the shape of examples 07a and 07b), the step after the loop head re-ran
  after every one of its own completions, on the head's previous output,
  until the default cap of 100 iterations. The head also re-ran on the other
  step's previous result. Paid LLM steps were called far more often than
  intended. A completed loop activity is now scheduled again only when a
  dependency has completed since it last did (a self-loop counts its own
  completion).
  - **Sequence numbers:** workflow state records a per-workflow completion
    sequence number for this (`completion_seq`, default 0). Activities
    completed before the upgrade keep the old behaviour, so workflows in
    flight are not stalled.
- **Loops of three or more steps run every step each round (#18).** Only the
  two ends of a back-edge were marked as loop activities, so a middle step
  ran once and never again. Every activity on the cycle is now a loop
  activity.
  - **No redeploy needed:** the orchestrator completes the loop marking of
    every definition it loads, from the stored back-edges, so definitions
    deployed before the fix and runs already in flight are fixed too.
  - **Behaviour change:** middle steps of such loops now count iterations
    (`{{ACTIVITY.iteration}}`), and with `iteration_scoped: true` they store
    per-round outputs.
- **A re-delivered completion from an earlier loop round is ignored (#18).**
  Event delivery is at-least-once. A loop activity already re-scheduled for
  its next round passed the status-based duplicate guard, so a re-delivered
  completion of its previous round was applied as new, advancing its
  iteration and giving its dependents spurious input. Completions whose
  iteration doesn't match the activity's current iteration are now ignored.
- **A loop's back-edge follows the order activities are written, not their
  keys (#26).** The search for the back-edge started from the alphabetically
  first key, so renaming steps could change how a loop ran. In the repair loop
  `run → check → fix → run`, `check` started before `run`. A loop with two
  branches could fail validation. The search now starts from the first written
  activity, so a loop starts at its first written step.
  - **Loops written with `dependency_of`** now get their back-edge marked when
    parsed, and conditions written there count as the loop's exit condition.
  - **Markings in the input are recomputed.** `is_back_edge` and
    `is_loop_activity` in a submitted definition (for example an exported one)
    are ignored, not kept alongside the computed ones.
  - **Deployed definitions are unchanged.** They and runs in flight keep the
    back-edge they were stored with. Redeploying an affected definition stores
    a new version. Examples 07a, 07b and 08a keep the same back-edge.

## [0.12.2] - 2026-11-21

### Fixed

- **A signaled activity runs.** After `POST /api/v1/workflows/{id}/signal`
  the orchestrator evaluated the activity again, found `wait_for_signal`,
  and tried to create its subscription a second time. The first row was
  still there, so every `wait_for_signal` activity failed with "Subscription
  already exists" as soon as it was signaled, inside a loop or not. A
  timeout with `on_timeout: continue` made the activity wait again instead
  of running. The orchestrator now queues the activity whose wait the event
  ended, and deletes its subscription.
- **A signal wait inside a loop takes a signal every round.** The signal API
  and the expiry checker published `ActivitySignaled` (and the timeout
  `ActivityFailed`) without an iteration, so the event dedup index dropped
  each round's after the first as a duplicate, while the API still answered
  `"signaled": true`; the workflow then waited for good. Subscriptions now
  record the loop round (migration `20261119000001` adds
  `activity_event_subscriptions.iteration`) and their events carry it.

## [0.12.1] - 2026-11-17

### Fixed

- **The orchestrator survives PostgreSQL going away.** When the database was
  unreachable for longer than the pool's acquire timeout, or at all while its
  hostname did not resolve (a recreated container), the orchestrator's poller
  returned the error and stopped for good. `serve` and `orchestrator` did not
  notice: the API and workers kept answering and the container stayed
  healthy while no workflow advanced. The poller now waits out connection
  errors (I/O, TLS, protocol, pool timeouts, SQLSTATE class `08` and
  `57P01`-`57P03`) on a backoff of 250 ms to 5 s, logging once when the
  database goes and once when it is back, and loses nothing it had read.
- **An event in flight during an outage is no longer skipped as poison.** A
  handler counted the database being unreachable toward the five failures
  that mark an event poison, so an outage of more than about 25 seconds
  skipped the event it was on, and the failure event replacing it could not
  be written either, which left its workflow hung. Connection errors are now
  retried without being counted.
- **The process exits when its orchestrator stops.** If the orchestrator
  task ends for any other reason (an error it cannot wait out, or a panic),
  `serve` and `orchestrator` log it, shut down and exit non-zero, so that a
  restart policy (`restart: unless-stopped`, a Kubernetes Deployment)
  brings them back.

## [0.12.0] - 2026-11-16

### Changed

- **No server-wide workflow timeout.** The orchestrator used to fail every
  workflow still running 300 seconds after creation
  (`KRUXIAFLOW_ORCHESTRATOR_WORKFLOW_TIMEOUT_SECS`), which killed workflows
  that wait on delays, schedules, signals or a busy queue. A workflow now runs
  until it completes or fails, unless its definition sets a top-level
  `settings.timeout` (seconds): the timeout checker now enforces that
  setting, which was previously parsed and stored but ignored. Submission
  fixes the deadline in a new `workflows.timeout_at` column (migration
  `20261116000001` backfills unfinished workflows), and the checker reads
  only a partial index of running workflows that have one, so workflows
  without a timeout cost it nothing however long they run. The
  `KRUXIAFLOW_ORCHESTRATOR_WORKFLOW_TIMEOUT_SECS` variable and
  `OrchestratorConfig::workflow_timeout` / `with_workflow_timeout` are
  removed; the variable is ignored if set. Activity timeouts and signal waits
  are unchanged.

## [0.11.1] - 2026-11-10

### Fixed

- **The server no longer uses about 1.5 MB of memory per client connection.**
  `serve` and `api` handed `axum::serve` a bare router, which axum 0.7 copies
  in full (every route and handler, including the OpenAPI document) for each
  accepted connection; the allocator then kept the peak after the connections
  closed and its per-thread arenas multiplied it. The server's memory was set
  by the largest number of simultaneous connections it had ever seen: about
  150 MB after 100, 2.4 GB after 1,000, and 530-700 MB under the benchmark
  suite. The router is now shared between connections. Measured
  (`benchmarks/README.md`, 2026-11-10): 34 MB after 1,000 simultaneous
  connections, 27 MB and flat across 30 passes of the suite (13,500
  workflows), throughput unchanged. On a Raspberry Pi Zero W the copy was
  about 1 MB per connection (0.8.3: 57 MB after 50 connections; with the
  fix: 17 MB after 200), against a recommended service limit of 150 MB.
  Present since at least 0.8.3.

### Changed

- **Benchmarks: Airflow 3.4.0** (was 3.0.1) on PostgreSQL 18, rerun with
  Kruxia Flow 0.11.0 and Temporal 1.32.2; binary, image and memory figures
  re-measured for all three (`benchmarks/README.md`, 2026-11-10). The suite's
  resource monitor takes the compose project name from
  `BENCH_COMPOSE_PROJECT` (default `benchmarks`).
- **Documentation: binary size corrected.** The Linux release binaries are
  13-15 MB (11.5 MB for the Raspberry Pi Zero build), not 7.5 MB. The README
  performance section now carries the current comparison with Temporal and
  Airflow and a measured footprint table.

## [0.11.0] - 2026-11-09

### Changed

- **The orchestrator handles events of different workflows concurrently**:
  one poller reads events in commit order and hands each to one of several
  partitions chosen by the workflow id; a partition handles its events one at
  a time. Events of one workflow are still applied serially in commit order,
  the durable cursor still never passes an unresolved event (it follows the
  resolved prefix of a bounded window of fetched events), and delivery is
  still at-least-once. A failing event is retried by its own partition and no
  longer stops other workflows while it is retried. New
  `KRUXIAFLOW_ORCHESTRATOR_PARTITIONS` / `--partitions` (default 8; 1 is the
  previous serial behaviour) and `KRUXIAFLOW_ORCHESTRATOR_MAX_IN_FLIGHT` /
  `--max-in-flight` (default 256) on `orchestrator`, and as environment
  variables on `serve`. Each partition uses up to two database connections:
  `orchestrator` rejects a pool smaller than 2 x partitions + 2, and `serve`
  runs fewer partitions with a warning. Measured against 0.10.0
  (`benchmarks/README.md`, 2026-11-09): the benchmark suite runs about twice
  as fast (Sequential-5 90 → 160 wf/s, Parallel-10 45 → 81, High-Concurrency-3
  140 → 269), the orchestrator's reaction time at 100 concurrent workflows
  falls from about 130 ms to about 22 ms, and one partition matches 0.10.0.
  No migration.
- **`EventSource` gains `poll_after()` and `has_pending_events_after()`**, for
  a consumer that reads ahead of its stored cursor. Both have default
  implementations in terms of `poll()` and `has_pending_events()`.

## [0.10.0] - 2026-11-08

### Added

- **Workflow events wake consumers on commit (`LISTEN`/`NOTIFY`)**: a
  statement trigger on `workflow_events` notifies the `workflow_events`
  channel when an insert commits, and each process's orchestrator and
  WebSocket broadcast poller poll as soon as it arrives instead of waiting
  out the backoff timer (previously up to 1s when idle). The notification is
  a wake-up only: every consumer still reads from its durable cursor, on every
  wake and on the timer, so a lost notification only delays an event. New
  `KRUXIAFLOW_EVENT_WAKE` / `--event-wake` (`notify` default, `poll` for the
  timer alone) on `serve`, `api` and `orchestrator`; if `LISTEN` fails
  (e.g. a transaction-mode connection pooler) the process logs a warning and
  falls back to polling. Measured against 0.9.1 (`benchmarks/README.md`,
  2026-11-08): on a quiet system the orchestrator picks up the first event
  after idle in about 6 ms instead of 456 ms on average (up to 1 s), and
  follow-up events in about 2 ms instead of 25 ms; at 10 concurrent workflows
  it reacts in 7 ms instead of 41 ms. The benchmark suite runs 31-38% faster
  (Sequential-5 15.4 → 21.3 wf/s, High-Concurrency-3 110 → 150 wf/s) with
  P50 latency down 28-32%, and all workflows complete.
- **Events held back by a long transaction are picked up within a second of
  its end**: an event that has committed is withheld while an older writing
  transaction is open anywhere on the PostgreSQL instance, and nothing
  announces that transaction's end. Before any wait longer than 50 ms the
  orchestrator and the WebSocket broadcast poller now ask whether committed
  events are waiting (`EventSource::has_pending_events`, one index probe)
  and, while they are, poll again after 50 ms, backing off to at most 1 s,
  instead of waiting out the idle timer (5 s with the wake). The probe is
  kept off the busy path, where it cost 8-10% of throughput: the first empty
  poll after a batch or a wake waits 50 ms without asking. The "long-running
  writing transaction" warning is now logged only while events are actually
  waiting behind it.
- **Workers are woken when work is scheduled (server-sent events)**: a
  trigger on `activity_queue` notifies when an activity is written as
  pending, the API server passes that on over the new
  `GET /api/v1/workers/wake?worker=<type>` stream, and the worker polls at
  once instead of waiting out its 100 ms poll timer. Work is still claimed
  only through `POST /api/v1/workers/poll`, and the built-in worker uses the
  stream through the API like any other worker. An empty poll response now
  says when the next delayed or retried activity is due (`next_due_ms`), so
  those still start on time while the worker's idle timer rises to 5 s with
  the stream connected. The Rust worker SDK (`kruxiaflow-worker`) and the
  built-in worker use the stream by default: `KRUXIAFLOW_WORKER_WAKE`
  (`sse` default, `poll`), `KRUXIAFLOW_WORKER_WAKE_POLL_INTERVAL` (5 s),
  `--worker-wake` / `--worker-wake-poll-interval` on `serve` and `worker`.
  Nothing has to be upgraded together: a worker that cannot get the stream
  (an older server, a server running with `KRUXIAFLOW_EVENT_WAKE=poll`, a
  buffering proxy turned off with `KRUXIAFLOW_WORKER_WAKE=poll`) polls as
  before, and older workers ignore the new response field. Measured against
  the event wake alone (`benchmarks/README.md`, 2026-11-08): an activity is
  picked up, run and reported in about 2 ms instead of 58-92 ms; a quiet
  five-step workflow completes in 31 ms instead of 483 ms (914 ms in 0.9.1);
  Sequential-5 at 10 concurrent runs 3.9x faster (21 → 82 wf/s) and
  Parallel-10 57% faster. At 100 concurrent workflows throughput is unchanged:
  the orchestrator, which processes events one at a time, is the limit there.
  An idle server does about a fifth of the database work it did (11 → 2
  transactions a second).
- **WebSocket event messages carry `position`** (the event's insert order),
  next to `id`. Clients keep deduplicating by `id`; `from_event_id` is
  unchanged.
- **Guard and repair for a database moved to a new cluster**: the event cursor
  orders by transaction id, and that counter belongs to the PostgreSQL
  cluster. After a `pg_dump`/restore or a logical-replication migration the
  stored ids are ahead of the new cluster's counter and events would silently
  stop being delivered. `serve`, `api` and `orchestrator` now detect this at
  startup and refuse to run (a running process logs it at `error` once a
  minute while idle, and `/health/ready` returns 503 with the reason), and
  the new `kruxiaflow rebase-events` command
  renumbers the stored events and cursors, keeping the stream order and every
  consumer's place in it. `pg_upgrade`, replica promotion and physical
  point-in-time recovery keep the counter and need nothing.
- **Stalled-stream warning**: when a poll finds nothing and a writing
  transaction has been open for more than 30s, the event source logs it
  (once a minute) with the backend `pid`, since such a transaction holds back
  event delivery until it ends.

### Changed

- **Commit-safe event cursor replaces the 0.8.1 visibility-grace window**:
  `workflow_events` gains `tx` (the inserting transaction, `xid8`) and
  `position` (insert order), and consumers read
  `(tx, position) > cursor AND tx < pg_snapshot_xmin(pg_current_snapshot())`
  ordered by `(tx, position)`. Every transaction below that xmin has finished,
  so no event can become visible behind a stored cursor. That makes delivery
  correct by construction and removes the 500ms grace window, its in-memory
  seen-set, its dependence on the orchestrator host's clock, and its
  throughput knee near 2,000 events/sec (every poll used to re-read the last
  500ms of events). The WebSocket broadcast poller, the reconnection replay
  (`from_event_id`) and the orchestrator health check use the same cursor:
  before, the poller and the replay had no grace window, so a late-committing
  event could be missing from a live stream or a replay. Trade-off: one
  long-running writing transaction anywhere on the Postgres instance delays
  event delivery until it ends.
- **Consumer loops drain, then wait**: after a non-empty batch the
  orchestrator and broadcast poller poll again at once; after an empty poll
  they wait for a wake or the backoff timer. The idle cap is 5s with the
  wake and stays 1s with `--event-wake poll`; an explicit
  `KRUXIAFLOW_ORCHESTRATOR_POLL_INTERVAL_MAX_MS` applies to both.
- **Worker SDK API** (`kruxiaflow-worker`): `WorkerConfig` gains `wake` and
  `wake_poll_interval` (code that builds it field by field needs
  `..WorkerConfig::default()`); `WorkerApiClient::poll` returns the claimed
  activities together with the next-due hint (`poll_activities` is
  unchanged); `WorkerApiClient::open_wake_stream` opens the stream.
- **`EventSource` API**: `update_position` takes an `EventCursor` (from
  `WorkflowEvent::cursor()`) instead of an event id; `WorkflowEvent` gains
  `position` and `tx`; `EventSource::wake()` (default `None`) exposes the
  wake signal; `EventSource::has_pending_events()` (default `false`) says
  whether committed events lie past a consumer's cursor, and a source whose
  `poll` can withhold committed events must implement it.

### Upgrading

- **Coordinated upgrade required.** Migration `20261108000001` replaces
  `workflow_event_consumers.last_event_id` with `(last_tx, last_position)`,
  backfilled so no consumer replays history, so old and new binaries cannot
  run side by side. Stop the orchestrator and API, run `kruxiaflow migrate`,
  start the new binaries.
- **The migration locks `workflow_events`** (`ACCESS EXCLUSIVE`) while it
  numbers every existing row and builds two indexes: seconds for a few
  million rows; run it in the upgrade's maintenance window on larger tables.
- **After a `pg_dump`/restore or logical-replication migration**, run
  `kruxiaflow rebase-events` before starting the services (they refuse to
  start until then).
- **`LISTEN` needs a session connection.** Behind PgBouncer in transaction
  mode, point the processes at the database directly to get the wake;
  otherwise they fall back to polling.

### Fixed

- **Inserts no longer fail on a connection after a rollback (PostgreSQL 17)**:
  the `uuidv7()` implementation used before PostgreSQL 18 keeps its state in
  session variables. If a connection's first `uuidv7()` call was in a
  transaction that rolled back, every later call on that pooled connection
  failed with `invalid input syntax for type bigint: ""` until the connection
  closed, so any insert relying on a `uuidv7()` default failed whenever it
  landed there. PostgreSQL 18+ (native `uuidv7()`) was not affected.
- **Email tests no longer race under cargo-nextest**: the tests that read the
  shared Mailpit inbox were marked `#[serial]`, which nextest's
  process-per-test model does not honor; `.config/nextest.toml` now puts them
  in a single-threaded test group.
- **`kruxiaflow profile` explains the real event poll query**; the
  `scripts/monitor_performance.sh` consumer-position log read a table that
  no longer exists and now reads `workflow_event_consumers.last_position`.

## [0.9.1] - 2026-11-06

### Fixed

- **`serve` streams live workflow events**: `serve` now spawns the workflow
  event broadcast poller, as `api` does. Before, a client on the
  workflow-events WebSocket got the replay from `from_event_id` and then only
  pings. ([#16](https://github.com/kruxia/kruxiaflow/issues/16))
- **`http_request` no longer logs credentials**: the `std` worker logged the
  full request URL at INFO on every request, every parameter (headers
  included) at DEBUG, and the URL again in error messages. Logs and errors
  now show the URL without userinfo or fragment and with each query value
  replaced by `REDACTED`. The DEBUG line lists header names and query keys
  but no values, and no body. The same redaction applies to the parameters'
  `Debug` output.
  ([#17](https://github.com/kruxia/kruxiaflow/issues/17))

## [0.9.0] - 2026-11-02

### Added

- **S3-compatible workflow file storage**: `serve`, `api`, and `worker`
  accept `--storage-provider s3` / `KRUXIAFLOW_STORAGE_PROVIDER=s3` with
  `KRUXIAFLOW_STORAGE_S3_BUCKET` (required), `_REGION`, `_ENDPOINT` (MinIO,
  Cloudflare R2, Ceph RGW; `http://` allowed) and `_PREFIX`. Credentials use
  the standard AWS chain (`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`, web
  identity, ECS task role, instance metadata). File content streams to the
  bucket (multipart above 8 MiB, ~24 MiB memory per upload) while metadata
  stays in PostgreSQL. Files already stored as Large Objects stay readable
  after switching, and move to S3 when overwritten. New migration: nullable
  `workflow_files.oid` plus a `storage_key` column. `postgresql` remains the
  default.
- **Configurable database pool size**: `serve`, `api`, `orchestrator`, and
  `worker` accept `--db-max-connections` / `KRUXIAFLOW_DB_MAX_CONNECTIONS`
  and `--db-min-connections` / `KRUXIAFLOW_DB_MIN_CONNECTIONS` (previously
  hardcoded per command; the defaults are unchanged). Each idle pool
  connection is a PostgreSQL backend process, so small hosts such as a
  Raspberry Pi can shrink the idle pool (e.g. `serve` from 10 to 2) and keep
  the maximum below PostgreSQL's `max_connections`.
- **Username/password sign-in for people**: the built-in dashboard signs in
  with a username and password by default (client credentials remain
  available behind a toggle). A password sign-in is remembered in the
  browser and renewed with the rotating refresh token until 30 days without
  use or **Sign out**; tabs renew one at a time so they never revoke each
  other's refresh token.
- **`kruxiaflow login` / `kruxiaflow logout`**: password login for client
  commands. Tokens are saved per API server in
  `~/.config/kruxiaflow/credentials.json` (mode 0600, `$XDG_CONFIG_HOME`
  respected); `kruxiaflow cost` uses the saved login when
  `KRUXIAFLOW_CLIENT_ID`/`KRUXIAFLOW_CLIENT_SECRET` are not set, reusing the
  access token until it expires and then renewing it.
- **`kruxiaflow seed-user`**: creates a user for password sign-in, or resets
  an existing user's password (also revoking their refresh tokens). Writes to
  the database directly, like `seed-client`.
- **LLM cost catalog**: Claude Fable 5.1, Opus 5.5 and Sonnet 5.5
  ([#14](https://github.com/kruxia/kruxiaflow/pull/14)), Claude Opus 5,
  Gemini 3.6 Flash and Gemini 3.5 Flash-Lite. Usage of these models was
  previously recorded at $0. README examples now fall back to the Gemini
  models instead of `openai/gpt-5.4-mini`.

### Changed

- **Only OAuth clients can create users**: `POST /api/v1/oauth/users` now
  returns 403 for tokens from the password or refresh-token grants.
  Client-credentials tokens (and the `--insecure-dev` principal) are
  unaffected.
- **Quickstart/compose isolation**: removed fixed `container_name`s and unprefixed
  volume names from the compose files. Each directory is now an isolated compose
  project with its own containers and data volumes; a second cluster fails fast on
  the port bind instead of silently replacing a running cluster, and
  `docker compose down -v` can no longer delete another cluster's data. Repo
  scripts use `docker compose exec` instead of fixed container names.

### Fixed

- **Overwriting a workflow file no longer leaks its Large Object**:
  re-uploading the same workflow/activity/filename replaced the metadata row
  but never unlinked the previous Large Object, leaving orphaned data in
  `pg_largeobject`. The replaced object is now unlinked in the same
  transaction, and concurrent uploads of one file are serialized.
- **OpenAPI: workflow definition upload declares YAML**
  ([#15](https://github.com/kruxia/kruxiaflow/issues/15)): the
  `POST /api/v1/workflow_definitions` request body now lists
  `application/yaml`, `text/yaml` and `application/json`; it previously
  declared only `application/json` although the handler parses YAML (and
  JSON as a subset of it), as the quickstart and README use.
- **Internal temp-dir parameter no longer leaks into activity inputs**: for
  any activity that declares `outputs`, the std worker injected
  `_kruxiaflow_temp_dir` (a per-workflow path) into the activity's
  parameters. `echo` returned it in its output, and because the result-cache
  key is computed from the parameters, the per-workflow path made caching
  miss across workflows for every such activity. The temp directory is now
  passed on `ActivityContext::temp_dir`, and parameters reach activities
  unmodified.
- **Sign-ins no longer stall the server**: bcrypt checks for the client
  credentials and password grants (and password hashing when creating users)
  ran inline on the async runtime. On a single-core host the runtime has one
  worker thread, so each sign-in froze the API, orchestrator, and built-in
  worker for the length of the bcrypt check (~3.5s on a Raspberry Pi Zero).
  bcrypt now runs on the blocking thread pool.

### Security

- **`serve` no longer logs the database password**: a failed database
  connection printed the full `DATABASE_URL`, including the password, in the
  error message (and so into journald or container logs). The error now
  reports only the connection failure.

## [0.8.3] - 2026-07-21

### Fixed

- **Dead-letters are now always self-explaining**: workflows failed by the
  engine itself (workflow timeout — e.g. queued work that no worker ever
  claimed because the worker was down) previously exposed
  `error_message: null` on the workflow list/detail APIs; the only reason
  lived in the unpersisted `WorkflowFailed` event payload, and no activity
  had failed for the API's activity-error extraction to find. The
  `WorkflowFailed` reason is now persisted to a new `workflows.error_message`
  column, the timeout reason diagnoses the cause ("N queued activities were
  never claimed by any worker — is a worker for this queue running?"), and
  the APIs return the most specific reason available: a failed activity's
  error first, the workflow-level reason as fallback.
  (nukumori-support-needs item 12, from the prod cutover day.)
- **Dead workflows no longer leave claimable work behind**: a workflow
  failed from outside the activity flow (workflow timeout) left its
  unclaimed queue rows `pending` — a worker coming back later would execute
  (and pay for) work whose results the terminal-state guards then discarded.
  Processing a `WorkflowFailed` event now cancels the workflow's unclaimed
  rows (pending and waiting); in-flight claimed work still drains normally.

## [0.8.2] - 2026-07-21

No user-facing changes (test coverage for `kruxiaflow cost` and the `serve`
lifecycle).

## [0.8.1] - 2026-07-20

### Fixed

- **Event delivery could silently drop events under concurrent load — the
  exact failure the polling EventSource exists to prevent** (caught by the
  benchmark suite at 100-way concurrency: 2 of 900 workflows hung with
  their work completed but the completion events stranded). Event ids are
  UUIDv7 assigned when the INSERT executes, but readers see commit order:
  an event committing milliseconds late could land behind an
  already-advanced consumer cursor and never be read. The orchestrator's
  durable cursor now trails a 500ms visibility-grace horizon (an in-memory
  seen-set keeps re-polled tail events from being reprocessed; the poll
  batch limit rose 100 → 1000 so the trailing window doesn't throttle
  high event rates). Event processing is now fully replay-idempotent, as
  at-least-once delivery requires — closing latent bugs that crash
  recovery or multiple orchestrators sharing a consumer could always
  trigger: a replayed `WorkflowCreated` re-initialized workflow state,
  WIPING activity progress and wedging the workflow; a replayed
  `ActivityCompleted` re-ran iteration management and cost recording (it
  now has the same duplicate guard as `ActivityFailed`); a replayed
  `ActivityWaiting` dragged a finished activity back to waiting; and a
  failed event's promised retry-on-next-poll never happened if a later
  event in the same batch succeeded (the cursor now only advances through
  the contiguous prefix of resolved events).

## [0.8.0] - 2026-07-20

### Added

- **First-class recurring schedules**: a schedule is a new resource that
  submits a workflow definition on a cadence — standard 5-field crontab
  (or 6-field with leading seconds) with IANA timezone support, or a fixed
  interval in seconds. CRUD at `POST/GET /api/v1/schedules` and
  `GET/PATCH/DELETE /api/v1/schedules/{id}`. The scheduler loop runs inside
  `serve` and the distributed `orchestrator` command (env-gated:
  `KRUXIAFLOW_SCHEDULER_ENABLED`, `KRUXIAFLOW_SCHEDULER_TICK_INTERVAL_MS`,
  `KRUXIAFLOW_SCHEDULER_BATCH_LIMIT`) and submits server-side — no client
  credentials ride the recurrence. Fire-once misfire policy (downtime
  collapses into at most one catch-up run), `overlap_policy: skip|allow`,
  and idempotent runs via `unique_key = schedule:<name>:<occurrence epoch>`;
  multiple engine instances are safe (SKIP LOCKED + unique_key).
- **Gemini cache-storage cost modeling**: new nullable
  `llm_models.cache_storage_price_per_million_token_hours` catalog column
  (seeded for Google Gemini models from the published storage prices),
  optional `cache_storage_token_hours` field on usage entries
  (completion/fail; additive under the worker-API contract-freeze
  discipline), priced server-side alongside cache writes. Token-hours
  reported for a model with no storage price record that component at 0
  with a warning. Exposed in `POST /api/v1/llm/models/search` and the
  `kruxiaflow-worker` SDK (`UsageEntry::cache_storage_token_hours`).
- **Dead-letter visibility over the API**: `GET /api/v1/workflows` rows and
  `GET /api/v1/workflows/{id}` now carry `error_message` (a failed
  activity's error), and each activity in the detail response exposes its
  `error`. Combined with the existing `status`/`definition_name` filters,
  failed workflows are fully diagnosable without SQL.
- **Worker SDK `Worker::run_once()`**: poll once, execute whatever was
  claimed to completion, and return the count — for smoke tests and
  `--once`-style worker binaries.
- **Cost CLI (`kruxiaflow cost`)**: terminal cost reporting against the REST
  API — `cost workflow <id> [--detailed]` (summary, tokens, budget %,
  per-activity/attempt breakdown with the model actually used after
  fallback), `cost analytics [--since 7d] [--group-by
  provider|model|definition|day]`, `cost top [--by
  workflows|definitions]`, and `cost export` (CSV). All commands support
  `--format table|json|csv`, authenticate via OAuth2 client credentials
  (`KRUXIAFLOW_CLIENT_ID`/`KRUXIAFLOW_CLIENT_SECRET`), and work
  credential-free against a `--insecure-dev` server.
- **Built-in cost analytics dashboard** at `/dashboard`: a self-contained
  page embedded in the binary (no Node build, no CDN assets, nothing added
  to the distroless image) served by the API server — spend over time,
  spend by provider and model, top workflows/definitions, cache hit rate,
  and budget enforcement events, with light/dark themes and 10s polling
  (differential: the page re-renders only when the data changed, so a
  refresh never disturbs scroll position or tooltips).
  The page is public; its data calls carry API auth (credential-free under
  dev mode). Sign-in exchanges client credentials for a token kept in
  `sessionStorage`.
- **Cost analytics API extension**: `GET /api/v1/cost/analytics` now accepts
  `group_by=provider|model|definition|day` and `limit`, and additionally
  returns `total_activities`, `avg_cost_per_workflow`, token totals and
  `cache_hit_rate`, `top_workflows`, `top_definitions`, budget-event counts,
  and recent `budget_events` — one server-side aggregation shared by the
  CLI, dashboard, and MCP tools. Existing response fields are unchanged
  (additive).
- **Budget enforcement events are now recorded, not just logged**: a new
  `activity_costs.budget_event` column ('abort' | 'downgrade'). The
  orchestrator's pre-execution abort writes a zero-cost line item
  (`budget_exceeded = true`, with the estimate that tripped the limit), and
  an `llm_prompt` fallback chain that skips models for budget reasons marks
  the completed row as a downgrade (the worker reports
  `budget_skipped_models` in the activity output). `/cost/history` rows now
  include `budget_event`.

### Fixed

- **Worker-activity retry backoff** (load-bearing for production LLM
  workloads): a failed activity's requeue now honors the definition's
  `retry` policy — exponential/fixed backoff computed by the queue
  (`scheduled_for = NOW() + backoff`) instead of the previous immediate
  requeue that burned all retries in milliseconds. Activities without a
  `retry` block get the default shape (exponential, base 2s, factor 2,
  cap 300s).
- **`kruxiaflow health` no longer reports DEGRADED against a healthy
  server**: the CLI has always parsed readiness checks as component objects
  (`{"status": ..., "message": ...}`) with an `orchestrator` entry, but the
  server returned flat strings and never reported the orchestrator — so
  `database` parsed as unknown, `orchestrator` was missing, and the overall
  verdict was DEGRADED (exit 1) on every version, failing container
  healthchecks while the engine served fine. `/health/ready` now returns the
  component-object shape the CLI expects and adds a real `orchestrator`
  check: event-consumption freshness from the orchestrator's durable
  consumer position (unhealthy when events sit unprocessed past a 30s grace
  period — the dead-orchestrator state). The orchestrator component is
  informational for the HTTP status (a distributed API server is not taken
  out of rotation by a separate orchestrator deployment), while the CLI
  folds it into its exit code — the right verdict for the all-in-one
  container, whose bundled-compose healthcheck already runs this CLI (and
  therefore reported the engine unhealthy on every prior version).
- **Event dedup is now attempt-aware — terminal failures can no longer be
  silently dropped** (the root cause of workflows stuck `running` after
  retries exhausted): `workflow_events`' unique constraint allowed only ONE
  `ActivityFailed` event per activity ever, so the first retryable failure
  occupied the slot and publish's `ON CONFLICT DO NOTHING` discarded every
  later failure event — including the terminal one. The dedup index now
  includes the payload's `attempt` (set by worker-reported failures, retry
  scheduling, and timeout failures); all other event types carry no attempt
  and keep their exact one-slot idempotency semantics.
- **Single retry authority — no more queue/orchestrator disagreement**: the
  queue decides retry-vs-terminal (it owns `retry_count`/`max_retries`) and
  the orchestrator now follows the `will_retry` in the `ActivityFailed`
  event instead of re-deciding from a different counter. This fixes both
  halves of the old mismatch: workflows stuck `running` after a terminal
  worker failure until a restart/timeout (dead-letters invisible to the
  status API), and zombie re-executions whose completions were discarded.
  Terminal failures now propagate to `WorkflowFailed` live, within one
  orchestrator poll interval. A retry that would exceed an LLM budget is
  cancelled in the queue (new `ActivityQueue::cancel_pending`) and fails
  permanently, preserving budget enforcement on the retry path.
- **`max_attempts` off-by-one**: `retry.max_attempts` now means total
  attempts. Previously it was projected into the queue's `max_retries`
  column unchanged, granting one extra attempt.
- **Failed workflows no longer hold their `unique_key` forever**: dedup now
  excludes `failed` workflows (partial unique index replaces the
  unconditional constraint), so a dead-lettered submission can be
  resubmitted under the same key. Concurrent duplicate submissions of the
  same key now both surface as 409 (the loser previously hit the raw
  constraint and got a 500).
- **Worker-reported failure messages were dropped**: the orchestrator read
  only the `error` payload key, but worker-reported failures publish
  `error_message` — failed activities recorded "Unknown error" (or
  nothing). Both keys are read now, so real error text lands in workflow
  state and the API.
- **Docker `latest` tag policy**: `latest` now moves only on release tags —
  rolling `main` builds publish only the date-sha tag, so `latest` always
  equals the newest release. `docker-compose.yml` and the quickstart
  document version pinning for production.
- The `activity_costs` total-cost trigger no longer fires for zero-cost
  rows, which would deadlock orchestration when a budget-abort marker was
  recorded while the event-processing transaction held the workflow row
  lock.

- **Automated crates.io releases**: the tag pipeline (`main-ci.yml`) now
  publishes `kruxiaflow-worker` via crates.io Trusted Publishing (OIDC, no
  token secret) after checks pass, alongside binaries and Docker images; the
  GitHub Release is created only when all three channels succeed. Re-running
  a tag run is idempotent (already-published versions are skipped).
  Server-internal crates are marked `publish = false`.
- **Rust worker SDK (`kruxiaflow-worker` on crates.io)**: new `worker-sdk`
  workspace crate — the complete external-worker loop for Rust applications:
  activity registration (trait, typed-params trait, and closure forms),
  semaphore-bounded polling, heartbeats with cancel-on-conflict, timeout and
  panic containment, retryable/terminal failure semantics, per-LLM-call usage
  reporting (`UsageEntry` on results *and* failures), OAuth2
  client-credentials auth with automatic refresh (credentials optional
  against a dev-mode server), and graceful drain on shutdown (in-flight
  activities finish or are re-queued as retryable — nothing lost or
  double-completed). Dual-licensed MIT OR Apache-2.0. The built-in std worker
  now runs on this SDK's poll loop (internal crate renamed
  `kruxiaflow-std-worker`; `kruxiaflow serve` / `kruxiaflow worker` behavior
  unchanged), so every deployment exercises the published code path.
- **External activity usage reporting**: `POST /api/v1/activities/{id}/complete`
  and `/fail` accept an optional `usage` list — one entry per LLM call made
  inside the activity (`provider`, `model`, `input_tokens`, `output_tokens`,
  `cache_read_tokens`, `cache_creation_tokens`, optional per-entry `cost_usd`).
  Each entry becomes an `activity_costs` row shaped like a built-in `llm_prompt`
  row; entries without an explicit cost are priced server-side from the
  `llm_models` catalog. External spend now counts against budgets and appears in
  `/cost`, `/cost/history`, `/cost/analytics`, and `workflows.total_cost_usd`.
  An unknown provider/model never fails the completion: the entry is recorded at
  cost 0 with a warning in the response body (`warnings`) and a WARN log.
- **Lump-sum cost recording**: a completion reporting only top-level `cost_usd`
  (today's wire shape, unchanged) now lands one cost row that counts against
  budgets — previously the value was display-only and external spend was
  invisible to budget enforcement. When `usage` entries are present, top-level
  `cost_usd` means cost *not covered by the entries* (e.g., a paid non-LLM API)
  and records its own row; never repeat entry costs there.
- **Failure-path cost reporting**: `/fail` accepts the same `cost_usd` and
  `usage` fields — a failed attempt that made LLM calls still spent the money.
  Spend is recorded under the failing attempt before retry scheduling, so the
  retry's budget check already sees it.
- **Workflow-level budgets enforced**: the top-level `settings.budget` block in
  a workflow definition (previously parsed and silently dropped) is now
  persisted with the definition, copied to `workflows.budget_limit_usd` at
  submission, surfaced by `GET /workflows/{id}/cost`, and enforced by the
  scheduling-time budget check alongside activity-level budgets.
- **Cache-write pricing in the model catalog**: new nullable
  `llm_models.cache_write_price_per_million` column (seeded via
  `cache_write_price_per_million` in `config/llm_models.yaml`, set to 1.25x
  input for Anthropic models). Reported `cache_creation_tokens` are billed at
  this price; models without one fall back to the input-token price. Exposed
  in `POST /api/v1/llm/models/search` responses and the `model_pricing`
  parameter enrichment. Google's Gemini explicit caching bills cache storage
  per token-hour instead of a write premium — modeled by the cache-storage
  price + `cache_storage_token_hours` entry field (see Added above).

### Changed

- `activity_costs.provider` and `.model` are now nullable (lump-sum and
  non-LLM cost line items have no provider/model); `/cost/history` returns
  `null` for those fields on such rows.

### Fixed

- Quickstart `catalog` init container failed with curl exit 23 on a truly
  fresh machine: the `curlimages/curl` default user (uid 100) cannot write to
  a newly created root-owned volume. It now runs as root; the keygen one-shot
  also chmods the generated dev keys to 644 so the non-root distroless server
  can always read them.
- README, docs, and landing-page budget snippets used `limit_usd`, which the
  schema has never accepted (`BudgetSettings` field is `limit`) — every
  copy-pasted first workflow failed validation. All launch assets corrected
  (the `budget_limit_usd` cost-API *response* field is unchanged and was
  already correct).

- **LLM model catalog refreshed to July 2026** (`config/llm_models.yaml`),
  verified against provider pricing pages. Added: Claude Fable 5, Opus 4.8/4.7,
  Sonnet 5 (introductory pricing through 2026-08-31 — bump to $3/$15 on
  2026-09-01), GPT-5.6/5.5/5.4 families, Gemini 3.5/3.1. Corrected: removed
  nonexistent `claude-haiku-4-6` and wrong Opus 4.1 ID; 4.6+ Claude models now
  show 1M context/128K output with no long-context premium; removed retired
  models (Claude 3.x, Gemini 2.0/1.5 — Gemini 2.0 shut down 2026-06-01).
  Examples, README, and landing updated off dead model IDs (including the
  never-valid `claude-haiku-4-20250415`).

- Docker builds broke when unpinned `cargo install sqlx-cli` began resolving
  to 0.9.0, which requires a newer rustc than the pinned base image. sqlx-cli
  is now pinned to 0.8.6 (matching the workspace's sqlx) and the base images
  bumped from `rust:1.90-bookworm` to `rust:1.97-bookworm`.

### Changed

- Release binaries now build with `--features redis-cache`, matching the
  Docker image's feature set.
- CI and releases unified into one pipeline (`main-ci.yml`): tag pushes run
  checks → binaries + versioned multi-arch Docker → GitHub Release, so nothing
  publishes unless clippy/fmt/tests pass; the redundant branch-push run for
  release commits is skipped (same SHA runs once, on the tag). Releases are
  cut with `cargo release <version>` (config under
  `[workspace.metadata.release]`); a preflight job fails fast if a tag doesn't
  match the workspace version.
- CI caching: prebuilt tool binaries (cargo-llvm-cov, sqlx-cli, cross) instead
  of source installs, cache-on-failure for cargo caches, Docker layer caching.
- **Compose unification**: the root `docker-compose.yml` is now the published
  quickstart file — pull-only (the `build:` section moved to
  `docker-compose.override.yml`, which Compose auto-loads for plain
  `docker compose up` in a checkout; `./docker` passes explicit `-f` lists and
  is unaffected), self-initializing (keygen + LLM-catalog one-shot containers
  with named volumes replace the bind-mounted `docker-keys/` and `config/`
  prerequisite), secure by default (`KRUXIAFLOW_INSECURE_DEV=true` opts in;
  fixed local OAuth client defaults otherwise, guarded by the new default
  127.0.0.1 API port binding). Redis now sits behind the `cache` compose
  profile with `KRUXIAFLOW_CACHE_PROVIDER` defaulting to `noop` (`./docker`
  enables both automatically; standalone users opt in via `COMPOSE_PROFILES`).
  Postgres/redis host ports moved to the override file and bind loopback only;
  the `platform: linux/amd64` pins are gone (images are multi-arch);
  `docker-compose.develop.yml` was renamed to `docker-compose.override.yml`
  and `quickstart/docker-compose.yml` removed.

- **License changed from AGPL-3.0 to Apache-2.0** (2026-07-15). All current and
  future releases are Apache-2.0; releases prior to this change remain AGPL-3.0.
  Client SDKs are Apache-2.0 as well (previously MIT); forthcoming Rust crates
  will be dual-licensed MIT OR Apache-2.0. Copyright holder: Kruxia Corp.
  See `docs/licensing-faq.md`.
- README and positioning rewritten around budgeted workflows (hard cost limits
  enforced in the engine); comparison table re-cut, human-in-the-loop approval
  gates documented as a first-class feature.

### Added

- **Insecure dev mode** (`--insecure-dev` / `KRUXIAFLOW_INSECURE_DEV`): local
  development without the OAuth token dance. Unauthenticated requests execute
  as a synthetic dev principal; presented tokens are still validated normally.
  Startup refuses non-loopback binds without a second explicit override, warns
  loudly, and surfaces the flag in `/health` and `/api/v1/info`. Production
  behavior with the flag absent is unchanged.
- **Quickstart** (the root `docker-compose.yml`, fetched straight from the
  repo's raw GitHub URL — no separate published copy): one curl +
  `KRUXIAFLOW_INSECURE_DEV=true docker compose up -d` runs Kruxia Flow +
  PostgreSQL on 127.0.0.1, with generated local keys and the LLM pricing
  catalog seeded — first budgeted workflow with zero auth steps. README
  Getting Started rewritten around this flow.
- Release CI (`.github/workflows/release.yml`): tagged releases build binaries
  (x86_64-linux-gnu, aarch64-linux-gnu, aarch64-macos) with SHA-256 checksums,
  publish multi-arch Docker images (`kruxia/kruxiaflow`), and create a GitHub
  Release. Fully static musl builds are deferred (musl does not currently build).
- `scripts/sqlx-prepare.sh`: regenerates the sqlx offline cache for the whole
  workspace including test targets, against a throwaway postgres — the `.sqlx`
  cache now covers `--all-targets` as CI requires.
- `NOTICE` file and `CHANGELOG.md` (this file).
