# Quick Start

Run your first **budgeted workflow** in under 5 minutes. You need Docker and
(optionally) an LLM API key — or [Ollama](https://ollama.com/) for a fully
local run.

## 1. Start Kruxia Flow

No clone required — fetch the compose file (it is the same `docker-compose.yml`
at the top of the repository) and start it:

```bash
curl -fsSL https://raw.githubusercontent.com/kruxia/kruxiaflow/main/docker-compose.yml -o docker-compose.yml
ANTHROPIC_API_KEY=your-key-here docker compose up -d
```

`OPENAI_API_KEY`, `GOOGLE_API_KEY`, and `OLLAMA_BASE_URL` work the same way —
set any of them, or none.

This runs Kruxia Flow (API + orchestrator + worker) and PostgreSQL. Two
one-shot init containers generate this install's RSA keypair and client
secret, and fetch the LLM pricing catalog used for budget enforcement.

```bash
# Verify it's up
curl -s http://localhost:8080/health
```

Every request needs a credential: the quickstart signs in as a deployment
does, and no setting turns that off. Create an API key and keep it in the
shell:

```bash
export KRUXIAFLOW_TOKEN=$(docker compose exec -T kruxiaflow /kruxiaflow api-key create --name quickstart)
```

The key is shown this once, and works until it is revoked. The examples below
send it in the `Authorization` header. [Credentials](#credentials) has the
other ways to sign in, and what to do with a key that is lost.

> The API port is published on `127.0.0.1`, so nothing is reachable from your
> network until you change that.

## 2. Run a Budgeted Workflow

Deploy a workflow with a **hard budget** — the engine estimates each LLM call
against published pricing and refuses to exceed the limit:

```bash
curl -s -X POST http://localhost:8080/api/v1/workflow_definitions \
  -H "Authorization: Bearer $KRUXIAFLOW_TOKEN" \
  -H "Content-Type: text/yaml" --data-binary @- <<'YAML'
name: quickstart_research
activities:
  - key: research
    worker: std
    activity_name: llm_prompt
    parameters:
      model:
        - anthropic/claude-sonnet-5      # preferred
        - openai/gpt-5.4-mini            # if budget is tight
      prompt: "In three concise bullet points: {{INPUT.topic}}"
      max_tokens: 500
    settings:
      budget:
        limit: 0.25
        action: abort
YAML
```

Submit it:

```bash
WORKFLOW_ID=$(curl -s -X POST http://localhost:8080/api/v1/workflows \
  -H "Authorization: Bearer $KRUXIAFLOW_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"definition_name": "quickstart_research",
       "input": {"topic": "why do LLM agent costs spiral?"}}' \
  | jq -r .workflow_id); echo $WORKFLOW_ID
```

## 3. See What It Cost

```bash
# Status and the answer
curl -s http://localhost:8080/api/v1/workflows/$WORKFLOW_ID \
  -H "Authorization: Bearer $KRUXIAFLOW_TOKEN" | \
  jq -r '.status, .activities[].outputs[]?.value.content'

# Cost summary — the payoff of that budget line
curl -s http://localhost:8080/api/v1/workflows/$WORKFLOW_ID/cost \
  -H "Authorization: Bearer $KRUXIAFLOW_TOKEN" | jq .

# Token-level breakdown per activity (provider/model actually used, cached tokens)
curl -s http://localhost:8080/api/v1/workflows/$WORKFLOW_ID/cost/history \
  -H "Authorization: Bearer $KRUXIAFLOW_TOKEN" | jq .
```

Using Ollama instead? Point `OLLAMA_BASE_URL` at your Ollama server (from
Docker: `http://host.docker.internal:11434`) and use an `ollama/...` model id
from `config/llm_models.yaml` — the whole pipeline runs locally.

> **Image tags**: `kruxia/kruxiaflow:latest` always equals the newest release —
> CI moves it only when a release is tagged, never for in-between `main`
> builds. For production deployments, pin an explicit version
> (e.g. `kruxia/kruxiaflow:0.7.0`) so upgrades happen on your schedule.

## Credentials

Every request to the API, the WebSocket streams and the MCP server carries a
credential. There are three, and all go in the same header,
`Authorization: Bearer <credential>`:

| Credential       | For                                            | Lasts                            |
|------------------|------------------------------------------------|----------------------------------|
| API key          | `curl`, scripts, an MCP client's configuration | Until revoked, or the expiry set |
| Client id/secret | Workers, the SDKs, anything that can renew     | The token it gets lasts 24 hours |
| User sign-in     | The dashboard, `kruxiaflow login`              | 30 days unused                   |

**An API key** is what step 1 created. Each has a name; `list` shows them, and
a key that is lost is revoked and replaced, since only its hash is stored:

```bash
docker compose exec kruxiaflow /kruxiaflow api-key list
docker compose exec kruxiaflow /kruxiaflow api-key revoke --name quickstart
export KRUXIAFLOW_TOKEN=$(docker compose exec -T kruxiaflow /kruxiaflow api-key create --name quickstart)
```

**The client id and secret.** The compose file has no secret in it. On the
first `up` it generates a client secret for this install and keeps it in a
volume, beside the signing keys. The client id is `kruxiaflow-local`
(`KRUXIAFLOW_CLIENT_ID`). Read the secret to run a worker, to use an SDK, or to
request a token:

```bash
export KRUXIAFLOW_CLIENT_ID=kruxiaflow-local
export KRUXIAFLOW_CLIENT_SECRET=$(docker compose run --rm keygen 'cat /keys/client_secret')

curl -s -X POST http://localhost:8080/api/v1/oauth/token \
  -d "grant_type=client_credentials&client_id=$KRUXIAFLOW_CLIENT_ID&client_secret=$KRUXIAFLOW_CLIENT_SECRET" \
  | jq -r .access_token
```

- **A secret of your own.** Set `KRUXIAFLOW_CLIENT_SECRET` before `up` (the
  `./docker` script does, from `.env`). It is used in place of a generated
  one. To change the secret of an install that is running, set it, run
  `docker compose up -d`, then `docker compose restart kruxiaflow`: the
  server gives the client the new secret when it starts.
- **An install from before the secret was generated.** It was seeded with a
  secret that was published in the compose file. The first start with this
  file and `kruxia/kruxiaflow` 0.17.0 or later replaces it with the
  generated one, and the published secret stops working. Anything you
  configured with the old secret needs the new one.
- **A client that cannot renew a token**, such as an MCP client, takes an
  [API key](api-reference.md#api-keys) of its own:
  `docker compose exec kruxiaflow /kruxiaflow api-key create --name <name>`.
- **The dashboard** at `/dashboard` signs in with a username and password, or
  with the client id and secret. Create a user with
  `docker compose exec kruxiaflow /kruxiaflow seed-user --username <name> --email <email>`,
  which asks for the password (see
  [User Accounts](api-reference.md#user-accounts)).
- **`KRUXIAFLOW_INSECURE_DEV`** did this job before 0.17.0, by letting
  requests in with no credential. It is gone: a server ignores the variable
  and requires a credential.

## Working from a checkout

The quickstart file is the repo's root `docker-compose.yml`. In a checkout:

```bash
git clone https://github.com/kruxia/kruxiaflow.git && cd kruxiaflow

./docker up              # full stack, pulled images, generated secrets
./docker up --examples   # + example workers, Mailpit, examples database
docker compose up        # development: builds from source via docker-compose.override.yml
```

The `./docker` script generates real random secrets into `.env` on first run
and enables the redis cache profile; see the compose file comments for the
knobs (`KRUXIAFLOW_PORT`, `COMPOSE_PROFILES=cache`, and friends).

## Stop Kruxia Flow

```bash
docker compose down        # keep data
docker compose down -v     # delete data volumes too
```

## Next Steps

- [Architecture](architecture.md) - Understand the system design
- [Budget Configuration](budget-configuration.md) - Set up cost controls
- [Loops Guide](loops-guide.md) - Build iterative workflows
- [Signals](signals.md) - Pause a workflow for human approval
