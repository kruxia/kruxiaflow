# Machine shop FAQ

Questions that come up about the machine shop, with short answers. For how it works in full, see [README.md](README.md).

- [Is the machine shop part of the engine?](#is-the-machine-shop-part-of-the-engine)
- [How do I run it?](#how-do-i-run-it)
- [Can I run a machine from the pages, or on its own?](#can-i-run-a-machine-from-the-pages-or-on-its-own)
- [How do I add a machine, or a compound one?](#how-do-i-add-a-machine-or-a-compound-one)
- [Why is it a workspace crate, not in `contrib/`?](#why-is-it-a-workspace-crate-not-in-contrib)
- [Is it cross-platform?](#is-it-cross-platform)
- [Why does the Stack look like a classic Mac?](#why-does-the-stack-look-like-a-classic-mac)
- [Does it use Python?](#does-it-use-python)
- [What does it show on 0.15.2?](#what-does-it-show-on-0152)
- [What's next?](#whats-next)
- [How can I help?](#how-can-i-help)

## Is the machine shop part of the engine?

No. It's a developer tool in its own crate, and none of it ships in the `kruxiaflow` binary or the Docker image.

- **Its own crate:** `kruxiaflow-machine-shop` (`machines/Cargo.toml`), a member of the workspace that's never published. Its library is empty.
- **The runner is an integration test,** `machines/tests/machine_shop.rs`. It starts an engine inside the test process, using only the workspace crates' public APIs. A release build doesn't build tests, so none of it reaches the binary.
- **Docker:** the released image holds only the `kruxiaflow` binary. `.dockerignore` leaves the shop out of the build context, except its manifest and empty library, which the workspace needs to resolve.

## How do I run it?

From a clone of the repository, with Rust and a PostgreSQL database:

```bash
DATABASE_URL=postgres://... cargo test -p kruxiaflow-machine-shop --test machine_shop -- --nocapture
```

| Test                                | Mode  | What it does                                                   | Time, roughly  |
|-------------------------------------|-------|----------------------------------------------------------------|----------------|
| `machine_shop_bench`                | bench | One machine at a time, so nothing else is running              | 1 minute       |
| `machine_shop_shop`                 | shop  | Every run of every machine at once, in one engine              | 15 seconds     |
| either, with `MACHINE_SHOP_PLUG=on` | plug  | Every run gets a twin that has the plug pulled partway through | 9 minutes      |

`MACHINE_SHOP_ONLY=domino-run,level-crossing` runs only those machines. Each run writes a results file and the two views, the Shop Floor and the Stack, under `target/tmp/machine-shop/` or `MACHINE_SHOP_OUT`. The views open from disk and load nothing from the network.

## Can I run a machine from the pages, or on its own?

**Not from the pages.** The Shop Floor and the Stack show results that are already written; they start nothing and talk to no server.

**One machine, with its card checked:** run the shop with `MACHINE_SHOP_ONLY` set to the machine's directory name.

```bash
MACHINE_SHOP_ONLY=railway-switch DATABASE_URL=postgres://... \
  cargo test -p kruxiaflow-machine-shop --test machine_shop machine_shop_bench -- --exact --nocapture
```

**On any running engine, without the card:** a machine's `workflow.yaml` is an ordinary workflow, so you can deploy it and submit a run, the same way as the main README's quickstart. Take the input from one of the card's runs:

```bash
curl -s -X POST http://localhost:8080/api/v1/workflow_definitions \
  -H "Content-Type: text/yaml" --data-binary @machines/railway-switch/workflow.yaml

curl -s -X POST http://localhost:8080/api/v1/workflows \
  -H "Content-Type: application/json" \
  -d '{"definition_name": "machine_railway_switch", "input": {"track": "left"}}'
```

If your server requires a login, add `-H "Authorization: Bearer $TOKEN"` to both. Done that way, nothing checks the result against the card, and you send any signals yourself. Three machines (`pull-start-mower`, `printing-press` and `vending-machine`) also keep state in a database through the secret `shop_db_url`, which only the runner provides.

## How do I add a machine, or a compound one?

A machine is a directory in `machines/` with two files. A compound machine is the same, with a workflow that combines about three engine functions instead of one.

1. **Pick a physical machine** whose behaviour is plain from the picture, so a bug looks like a jam: a step that never runs, or runs twice.
2. **Write `workflow.yaml`,** an ordinary workflow with a unique `name`, using real activities such as `echo`.
3. **Write `card.yaml`:**
   - `kind`, `simple` or `compound`;
   - a `picture`, and an `edge` reading that puts the machine in an edge setting;
   - the engine `functions` it exercises;
   - one or more `runs`, each with its input and what should happen: the workflow's status, and every step's status and run count.
4. **Write the expectations from the docs and the intended behaviour,** never by running the machine and copying what it did.
5. **Run it alone** with `MACHINE_SHOP_ONLY`, then every machine in both modes.

The full card format, signals, and state kept across attempts are in [README.md](README.md#a-machine).

**A run with a failure in it** follows the engine's rules for how a workflow ends: the workflow fails when its first step fails for good, the steps that had not started are `skipped`, and nothing runs after that. A step conditioned on a failure needs `settings.success`, and its run ends `completed`. See [How a machine ends](README.md#how-a-machine-ends).

**To turn a bug into a trap,** add `trap:` with the issue number to the card of a machine that shows it. Its runs come out "known broken" until the fix lands, then "fixed". Take the label off in the branch that fixes it. No machine carries the label today: every bug a machine was built for is fixed.

## Why is it a workspace crate, not in `contrib/`?

It's kept visibly separate from the engine, as its own crate, but not in `contrib/`, for two reasons:

1. **`contrib/` holds add-ons that users run beside the engine,** such as a sandboxed worker. The shop is something developers run against the engine.
2. **A crate outside the workspace builds the engine a second time.** It has its own lock file and its own `target/`. As a workspace member, the shop shares the one build.

Where it lives and its name are still open.

## Is it cross-platform?

Yes.

- **No OS-specific code.** The runner needs Rust, PostgreSQL and `git` (for the branch name). Pulling the plug aborts the engine's tasks inside the test process; it sends no operating-system signal.
- **Linux:** CI's test job on Ubuntu runs bench and shop mode with the rest of the workspace.
- **Not yet tried:** plug mode has run on macOS only, and Windows hasn't been tried. Results record where they ran (`MACHINE_SHOP_HOST`, or `<os>/<arch>`), so runs from different hosts can sit side by side in the same views.

## Why does the Stack look like a classic Mac?

It's a style: a homage to HyperCard, and any browser renders it.

- **The Stack** draws one card per machine in 1-bit ink on paper, on a dithered desk. It borrows the look, not Apple's artwork, names or fonts. It asks for Geneva and Monaco, and falls back to Verdana, DejaVu Sans and the system monospace font. It has a light and a dark theme.
- **The Shop Floor** has a look of its own and uses the system's fonts.
- Both are plain HTML files with everything embedded, so they open the same way on any OS.

## Does it use Python?

No. Every step of every machine runs on the Rust std worker: 106 steps are `echo` and 7 are `postgres_query`. There's no Python file or Python project in `machines/`. A machine that ran steps on the Python worker would bring Python in; none does today, though machines that run code are one of the directions in [What's next?](#whats-next).

## What does it show on 0.15.2?

Every run does what its card says, in both modes: 48 runs of 25 machines. With the plug pulled, no twin hung or came out different. These are the pages in `views/rendered/`, from 2026-12-24 (UTC):

| Tree              | Mode  | Works    | Twins identical | Twins hung | Twins missed |
|-------------------|-------|----------|-----------------|------------|--------------|
| `main` at v0.15.2 | bench | 48 of 48 | 47 of 48        | 0          | 1            |
| `main` at v0.15.2 | shop  | 48 of 48 | 48 of 48        | 0          | 0            |

- **No run is a trap now.** The nineteen machines built as traps do what their cards say, and their labels are off, so a run that goes wrong fails the test.
- **The twin that was missed** (`drawbridge`, "keeper gives no height") had its plug pulled after the workflow had already finished, so it tested nothing. It's not a failure.
- **On v0.15.1 one twin hung,** and 0.15.2 fixed it. `pipe-organ` ("every key at once") had its plug pulled after event 8 of 30: five pipes stayed pending after the restart and the chord never ran. Their queue rows said `completed`, but no `ActivityCompleted` event had been written for them, so the orchestrator never heard. That was #55, a worker's report recorded without its event. With the same seed, and so the plug pulled at the same point, the twin is identical on 0.15.2.
- **Three machines changed with 0.15.0's rules for how a workflow ends.** The dead man's switch, the jukebox and the pull-start mower each have a step that runs when another fails. They now say in `settings.success` what their success is, and end `completed` on that branch. See [How a machine ends](README.md#how-a-machine-ends).

## What's next?

The shop is an R&D exploration, so where it goes is open. Some directions it could take:

- **Machines that run code.** Every step today is a built-in activity on the Rust std worker. Machines whose steps run code, such as Python on the Python worker or model-written code in a sandbox, would show how the engine treats code it didn't write: a step that fails, hangs or runs out of time partway through, its retries, and what happens to it when the plug is pulled mid-run.
- **Machines that call models,** where budgets and costs come into play: a step that would go over its budget, or falls back to a cheaper model.
- **Harder ways to pull the plug.** Today the plug stops the engine's tasks inside one process, and PostgreSQL keeps running. Killing the process, cutting the engine off from the database, or restarting the database would each test durable execution further.
- **More places to run it:** small edge hardware such as a Raspberry Pi, Windows, and plug mode on Linux, with each host's results side by side in the same views.
- **Views that follow the engine over time,** built for every run instead of by hand, so a change in behaviour shows up the day it lands.
- **Its home and its name.** It lives in `machines/` today, and "machine shop" was the first name; "makerspace" may fit the Rube Goldberg inspiration better.

## How can I help?

- **Run it on another host,** and share the results file. Set `MACHINE_SHOP_HOST` to a label for the hardware, such as `pi-5`; the label is all the results record about the machine. Runs from several hosts appear side by side in the same views.
- **Add a machine,** especially a compound one that combines functions no machine combines yet. Interactions are where the most interesting behaviour shows up.
- **Turn a bug into a trap** when you file an issue, so its fix shows up as "fixed".
- **Read the views and say what's unclear:** a term the glossary doesn't explain, or a picture that doesn't match what the machine does.
- **Suggest a direction,** or a machine for one of the directions above.
