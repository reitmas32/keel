---
name: keel-cli
description: Operate releases, database credentials and Dokploy with the keel CLI safely — create, promote, approve and deploy versions through the keel server after CI passes, roll back, freeze scopes, read versions, changes, deploys, status and redacted logs; create, rotate and revoke Postgres and MongoDB users with `keel db`; and change anything else on Dokploy (env, Compose, mounts, new databases, backups, start/stop) only through expiring plans a person approves. Use when the user wants to deploy, ship, promote, approve or roll back a version, freeze deploys, or see what a deploy would change; asks what runs where, whether a service is up, for logs, or why a deploy failed; needs a database user, DSN or password rotation for a service; wants to change an env variable, edit a Compose, add a mount, create a database or backup, start, stop or redeploy on Dokploy; prepare a repo for keel; or when a keel command fails (keel_managed, locked, unauthorized, forbidden, drift, ci_failed) — even without naming keel.
metadata:
  version: "0.13.0"
  owner: fundathyon
---

# keel CLI

`keel` is one binary with two halves:

- **keel versions and deploys** go through the keel server: `create-version`,
  `versions`, `deploy`, `promote`, `rollback`, `approve`/`reject`,
  `lock`/`unlock`, `scopes`, `deploys`, `changes`, `status`, `logs`, `whoami`.
  The server queues a deploy and only touches Dokploy after the repository's
  GitHub Action reports that CI passed for that tag.
- **Database credentials** go through the keel server too: `keel db` links a
  Postgres or MongoDB service of Dokploy and creates, rotates and revokes its
  users, writing each DSN to a scope's env without showing it.
- **Direct Dokploy operation** uses the person's local Dokploy API key: redacted
  reads (`get …`, `env diff`, `api`, `compose diff`) and changes only through plans —
  `plan <kind>` describes the change, a person approves it, `apply` runs that
  exact plan once.

Run it from the repository the conversation is about: the folder decides the
keel app and, through each instance's `paths`, the Dokploy instance.

Words keel uses:

- **app** — a GitHub repository linked to keel (created in the keel admin,
  under `/apps`). Versions, deploys and the CI token belong to an app.
- **scope** — a deploy target inside an app: an alias such as `prod` or `stg`
  that points to one Dokploy application or compose. Every keel command picks
  it with `-s/--scope` (`--service`, the name before keel-cli 0.3.0, still
  works in old scripts).
- **service** — only for things on Dokploy's side: applications, composes and
  databases (`keel get services`, the Dokploy plans). A Dokploy service may or
  may not be a keel scope.

The CLI talks to keel servers before v0.7.0 too: it falls back to their old
routes on its own, and its `--json` keeps the old `service` key next to
`scope`.

Full flags of every command: [references/commands.md](references/commands.md).
Every error kind and what to do: [references/errors.md](references/errors.md).

## Ground rules

1. **Never `apply` without an explicit yes from a person for that exact plan.**
   Show the plan summary and its target first (step 3 of the Dokploy workflow).
   A yes to an earlier plan, to another service or to "do everything" is not a
   yes to this one. One plan, one approval, one apply.
2. **Ask before `create-version`, `deploy`, `promote`, `rollback`, `approve`,
   `reject`, `lock`, `unlock` and every `keel db` change.** They publish a tag,
   change what is running, who may deploy or who can reach a database;
   none of them is a plan, so your question is the only review. Say the
   version, the scope and what runs there now (`keel changes` shows the
   commits), and wait. `-y` skips keel's own confirmation, so it needs the
   person's yes in the chat first.
3. **Application versions go through keel, not Dokploy.** If a Dokploy service
   is a keel scope, deploy it with `keel deploy -s <scope> -v <version>` and
   undo with `keel rollback`. Never work around `keel_managed` (for example by
   changing the tag variable or using `--not-keel-managed` to skip a check you
   could not run), and never work around `locked`: a locked scope was frozen
   by a person on purpose; only they decide to `keel unlock` it.
4. **Secret values never go on the command line and never pass through you.**
   No `--set KEY=value` (it does not exist on purpose), no secrets in
   arguments, no `cat` of env files, instance files or plan files. See
   "Change env variables" below.
5. **No deletes.** The CLI has none on purpose. If a service, database,
   volume, mount or domain has to go, tell the person to do it in the
   Dokploy panel.
6. **One change at a time.** Plan, approve, apply, verify; then the next. No
   loops over services or scopes.
7. **Agents pass flags; prompts are for people.** Without a terminal keel does
   not ask and fails with `missing_input` (32): always pass `-s` and `-v` (or
   `-r`), `-y` for an approved rollback or promote, `-m` for `lock`, `--org`
   and `--api-url` for `login`. Add `--json` whenever you parse output.
   Never pass a personal token (`--token`) yourself: the person runs
   `keel login` in their own terminal.
8. **Report what happened, not what you expected.** A queued deploy is not a
   deployed one until keel says `deployed`; an applied plan is not a working
   service until you read its deployments and logs.
9. **No other channel.** If keel cannot do something, say so. Do not fall back
   to the Dokploy UI, `curl` against its API, SSH, or the old `dokploy-agent`
   binary.

## keel or Dokploy?

Start every session with:

```sh
keel context --json      # keel org and app (this repo); Dokploy instance and why it was chosen
```

| The person wants… | Use |
| --- | --- |
| A new version, deploying it | `keel create-version`, `keel deploy` |
| What a deploy would bring (commits, PRs) | `keel changes -s <scope> [-v <tag>]` |
| Promote what staging runs to production | `keel promote --from stg --to prod` |
| To undo a deploy of a version | `keel rollback` (or `--rollback-on-failure` on deploy/promote) |
| Freeze or unfreeze deploys of a scope | `keel lock -s <scope> -m <reason>`, `keel unlock -s <scope>` |
| Approve or reject someone else's deploy waiting for approval | `keel approve <id>`, `keel reject <id> -m <reason>` |
| A database user for a service, its DSN in a scope's env, rotate or revoke it | `keel db create <db> <user> -a … -s <scope>`, `keel db rotate`, `keel db revoke` |
| A new Postgres or Mongo **service** on Dokploy | `keel plan postgres-create` / `mongo-create` → `keel apply`, then `keel db link` |
| Compare env variables of two services (names only), or check some keys are equal | `keel env diff <svcA> <svcB> [--key KEY]` |
| Prepare a repo for keel (workflow, app, secrets), or audit it | `keel init`, `keel init --check` |
| Install these skills in a repo | `keel skills add keel-cli` |
| What runs where, is it up, what CI says | `keel status`, `keel scopes`, `keel versions` |
| Deploy history of the app, why one failed | `keel deploys`, `keel deploys <id> --log` |
| Logs of a scope | `keel logs -s <scope>` |
| Logs or deploy log of any Dokploy service | `keel get logs`, `keel get deploy-log` |
| Env variables, Compose, mounts, databases, backups, start/stop | `keel plan …` → `keel apply` |
| Redeploy a service that is **not** a keel scope | `keel plan redeploy` → `keel apply` |
| Run Dokploy's «Setup Server» on a remote server already registered in Dokploy | `keel plan setup-server --server <name or id> --ssh-key <path>` → the person runs `keel apply` in their own terminal (it asks for the sudo password and, for a new host key, a confirmation) |
| Copy a Docker volume of one Compose into another Compose's volume, also across servers (no SSH) | stop the source (`keel plan stop` → apply), then `keel plan volume-copy --from <svc> --from-volume <vol> --to <svc> --to-volume <vol> --source-address <source server IP the destination reaches, e.g. Tailscale>` → `keel apply` |
| Redeploy a keel scope at the version it already runs | `keel deploy -s <scope> -v <current version>` |

`keel deploys` lists deploys that went through keel; `keel get deployments`
lists Dokploy's own deployments of a service, including any made outside keel.

## Workflow: release and deploy a version

1. Read the state: `keel status --json` and `keel versions --json -n 5`.
2. Choose the version. If the `keel-release` skill is installed, use it to
   pick the number and prepare the version files; otherwise propose the next
   semantic version (`vMAJOR.MINOR.PATCH`) and let the person decide.
3. Ask, naming everything that will happen:

   > **Release:** `v1.4.0` from branch `main` at `<sha>` (pushes the tag; CI starts)
   > **Deploy:** to scope `stg` (Dokploy `shop/staging/api`, runs `v1.3.2` now)
   >
   > Go ahead?

4. On yes, create and deploy in one command, so nobody else's version can
   slip in between:

   ```sh
   keel create-version v1.4.0 -d stg --wait --json
   ```

   `create-version` refuses with `git_state` (27) when the origin is not the
   active org's, the branch is not in sync with its remote, the tag exists or
   the version is not `v`-prefixed semver. Report the reason; do not push,
   rebase or delete tags to get past it unless the person asks.
5. `--wait` follows the deploy: `waiting_ci → ci_passed → deploying →
   deployed`. It exits 0 on `deployed` and 28 (`ci_failed`) on `ci_failed`,
   `deploy_failed` or `expired`. CI can take minutes; that is normal.
6. To move what one scope runs to another (promotion), show what changes,
   ask, then:

   ```sh
   keel changes -s prod -v v1.4.0 --json          # commits and PRs prod would get
   keel promote --from stg --to prod -y --rollback-on-failure --json
   ```

   `promote` deploys the exact tag and commit the source scope runs; it
   refuses (`refused`) when the source has nothing deployed or the target
   already runs it (`--force` redeploys it). `--rollback-on-failure` (also on
   `deploy`) waits and, if Dokploy fails (`deploy_failed`), deploys again what
   the scope ran before; it still exits 28 and the error's `details` carry
   both `deploy` and `rollback`. Report both. To deploy a specific version
   instead: `keel deploy -s prod -v v1.4.0 --wait --json`.

   Prefer `-v` (exact) for production. `-r` takes the highest version whose CI
   passed. Avoid `-l` (highest tag whatever its CI) outside staging: without a
   terminal it deploys someone else's newer version with only a warning.

## Workflow: roll back

1. `keel deploys -s <scope> -n 10 --json` — what is deployed now and what was
   before. `rollback` goes back to the previous version that reached
   `deployed` there, skipping failures; `--to <tag>` picks an earlier one that
   was deployed in that scope.
2. Ask: "Roll back `prod` from `v1.4.0` to `v1.3.2`?" Wait for yes.
3. Run it: `keel rollback -s prod -y --json` (or `--to v1.3.2`). It refuses
   while another deploy of that scope is in progress. A second rollback undoes
   the first.
4. Add `--wait` to follow it to a final state, then check the logs.

## Workflow: freeze deploys

During an incident or a release freeze a person may lock a scope:
`keel lock -s prod -m "incidente 4521"`. keel then refuses every deploy,
promote and rollback to it with `locked` (31); `keel scopes` and
`keel status` show who locked it, when and why. Lock or unlock only when the
person asks; on `locked`, report the reason and stop.

Each person has a role in keel — viewer, publisher (create versions),
deployer (deploy, promote, rollback), maintainer (also lock) or admin — that
can change per app and scope (e.g. deployer on `stg`, viewer on `prod`). Check with
`keel whoami` before acting for someone; on `forbidden` (33) report it and
stop.

Some scopes ask for approval: a deploy waits ("espera aprobación" in
`keel deploys`) until another maintainer runs `keel approve <id>` or
`keel reject <id> -m <reason>`. Only when the person asks; you can never
approve your own. Inside an organization or app freeze window deploys are
refused; `--force-freeze <reason>` overrides it (audited and notified) only
when the person explicitly asks.

## Workflow: database credentials (`keel db`)

keel creates one login per service in a Postgres (a role, with access by
schema) or MongoDB (a user in `admin`, with a role per database), generates
its password and writes the DSN to a scope's env. Reading (`db list`, `db show`)
needs viewer; every change needs a keel admin and `KEEL_SECRETS_KEY` on the
server. All of it is audited.

```sh
keel db list --json                          # linked databases, engine, admin saved?, credential count
keel db show <db> --json                     # by name or id: connection and managed users
keel db schemas <db> --json                  # databases (and Postgres schemas) the admin sees, live
keel db create <db> <user> -a public:read -a hooks:owner -s <scope> [--env POSTGRES_DSN] --json
keel db create <db> <user> -a events:readwrite -s <scope> --json   # MongoDB: base:nivel, env MONGO_URL
keel db access <db> <user> --add <s>:write --remove <s> --json   # change what it reaches (no new password)
# <s>:write+create also grants CREATE on the database: for apps that run CREATE SCHEMA IF NOT EXISTS at startup
keel db rotate <db> <user> -y --json         # new password, rewritten in the same scope's env
keel db revoke <db> <user> -y --json         # drops it (Postgres: what it owns passes to the admin)
keel db apply <db> roles.json -s <scope> --owner <gh-owner> --dry-run --json   # plan a roles catalog
keel db apply <db> roles.json -s <scope> --owner <gh-owner> -y --json          # then create/adopt them
```

- **Always pass `-s <scope>`.** The DSN goes to the scope's Dokploy env and
  never passes through you; tell the person to redeploy the scope. Without
  `-s` (or if writing the env fails) keel prints the password and DSN once:
  never run that yourself — give the person the command for their terminal.
- `-a` is `[base.]schema:nivel` in Postgres (`read`, `write` = SELECT/INSERT/
  UPDATE without DELETE, `readwrite`, or `owner` of a new schema for migrations) and `base:nivel` in MongoDB (`owner` is
  `dbOwner`; the database may be new).
- `--adopt` takes over a Postgres role that already exists (new password,
  accesses added). `keel db apply` does it for every role of a `roles.json`
  catalog (`schemas` → write, `owns` → owner of an existing schema and its
  tables, `reads` → SELECT on the tables named); always show the person the
  `--dry-run` plan first, then run it with `-y` once they agree, and tell them
  to redeploy each service.
- Admin credentials: `keel db admin <db> --from-dokploy` (no secret involved).
  Typed ones are the person's: they run `keel db admin <db> --user <u>` in
  their terminal. Never handle that password.
- `link`, `set`, `unlink` and `admin` are setup a person asks for. keel reaches
  the database through Dokploy's internal network, or `--connect-host/-port`
  (Tailscale, a published port). A `502` that says `keel no alcanza` is that.
- Errors: `forbidden` (33) not a keel admin; `error` with "KEEL_SECRETS_KEY"
  means the server has database credentials off; `service_not_found` (4) is
  an unknown database name (`keel db list`).

## Workflow: diagnose a failed or stuck deploy

```sh
keel deploys -s <scope> -n 10 --json      # status, error and id of each deploy
keel deploys <id> --log                   # timeline + Dokploy's deploy log, redacted
keel versions --json                      # did CI pass for that tag? failed runs link to GitHub
keel logs -s <scope> --since 15m          # what the containers print now
keel logs -s <scope> --search error -f    # follow live; stops on Ctrl-C
```

| Status | Meaning | Next step |
| --- | --- | --- |
| `waiting_ci` | Queued; the Action has not reported yet | `keel versions` — is CI running? It expires after the server's CI window |
| `ci_failed` | CI failed for that tag: nothing was deployed | Share the run link from `keel versions`; the fix is a new version |
| `expired` | CI never reported in time | Check that the Release workflow ran and can reach the keel API |
| `deploy_failed` | CI passed, Dokploy failed | `keel deploys <id> --log`, then `keel logs -s <scope>` |
| `deployed` but broken | Running, misbehaving | `keel logs -s <scope> --since 30m --search …`; propose a rollback |

For a Compose with several containers pass `--container web` (or whichever
service). For a service that is not a keel scope, use
`keel get deployments <svc>`, `keel get deploy-log <svc> [--deployment <id>]`
and `keel get logs <svc> [--container …] [-f]`. `get deploy-log` also works
for databases (it falls back to the service's logs). Read logs before
proposing a fix: a redeploy rarely cures a crash.

Logs are redacted on a best-effort basis. If a line still shows something
that looks like a credential, do not repeat it: name the service and the line.

## Workflow: change Dokploy (plan → approval → apply)

### 1. Locate the Dokploy

`keel context --json` names the instance (`organization/instance`) and why it
was chosen: `--target`, `KEEL_TARGET`, the folder (`paths`), `default`, or the
only instance. Check it matches the project being discussed.

- `target_unmapped` / `target_ambiguous`: show `details` (instances and their
  folders, or the candidates) and ask. Pass `--target org/instance` only after
  the person answers — never on a guess.

### 2. Read before proposing

```sh
keel get services [filter]                 # apps, Composes and databases with status
keel get service <svc>                     # source, image, env keys, domains; DB connection details (password redacted)
keel get env <svc>                         # env KEYS and value lengths, never values
keel get compose --service <svc> --show-compose
keel get mounts <svc>  ·  keel get domains <svc>
keel get backups <db>  ·  keel get destinations
keel get env-backups [svc]                 # env saved before each env change (local)
```

A service is `name`, `environment/name` or `project/environment/name`. On
`service_ambiguous` show `details.candidates` and ask, unless the conversation
already makes it clear — then use the full `project/environment/name`.

### 3. Plan, show, stop

Create the plan, then show it in this shape and wait:

> **Change:** `env-patch` on `shop/production/api` — changes `SENTRY_DSN` (61 chars), removes `OLD_FLAG`, then redeploys
> **Dokploy:** `acme/production` — https://dokploy.example.com (selected by folder)
> **keel:** not a keel scope / scope `prod` of `acme/shop` / not verified with keel
> **Warnings:** whatever the plan lists, verbatim
> **Revert:** `plan env-restore shop/production/api --backup <timestamp>`
> **Plan:** `<plan_id>`, expires `<expires_at>`
>
> Apply it?

Take every field from the plan's output (`operation`, `changes`, `target`,
`keel`, `warnings`, `expires_at`), not from what you meant to do.

| Need | Plan |
| --- | --- |
| Change some env variables | `plan env-patch <svc> --set KEY --unset KEY --set-from-file KEY=/abs/path [--redeploy]` |
| Replace the whole env | `plan env-set <svc> --file <new.env> [--redeploy]` |
| Copy a secret from one service to another | `plan env-copy --from <svc> --to <svc> --key KEY[:DEST] [--overwrite] [--redeploy]` |
| Undo an env change | `plan env-restore <svc> --backup <timestamp> [--redeploy]` |
| Change a Compose file | `get compose --write-to` → edit → `compose diff` → `plan compose-update` (below) |
| New Compose | `plan compose-create --environment <project/env> --name <n> --file compose.yaml [--server …]` |
| Compose source, name, description | `plan compose-settings <svc> [--source-type raw] [--name …]` |
| Volume, bind or file mount | `plan mount-create <svc> --type volume\|bind\|file --mount-path /x [--volume-name … \| --host-path … \| --file …] [--redeploy]` |
| New Postgres / Mongo | `plan postgres-create …` / `plan mongo-create …` (password from `--password-env VAR`, read at apply), then `plan deploy` |
| Scheduled DB backup | `plan backup-create <db> --database … --destination … --schedule "30 3 * * *" --prefix … --keep-latest-count N` |
| Deploy, redeploy, start, stop a non-keel service | `plan deploy\|redeploy\|start\|stop <svc>` |

The keel rule, checked when planning:

- `plan deploy|redeploy` on a keel scope of this app → `keel_managed` (25):
  use `keel deploy -s <scope> -v <version>` or `keel rollback -s <scope>`.
- env plans may not change or remove a keel Compose scope's tag variable
  (`DOCKER_TAG` unless the scope names another) → `keel_managed`.
- `compose-update` on a keel scope warns if the image stops using the tag
  variable: keel could no longer deploy it. Treat that warning as a blocker
  to raise with the person.
- In a keel app's repo where the keel server cannot be asked → `keel_unreachable`
  (26). Report it. `--not-keel-managed` exists for a service the person
  confirms is not a keel scope; never add it on your own.
- Outside a keel app's repo the plan only notes "no verificado con keel" (not
  verified with keel) — show that note in the summary.

### 4. Apply exactly that plan

```sh
keel apply --plan <plan_id> --approve <approval_token_sha256>
```

Lost the token after a long conversation? `keel plan show <plan_id>` (or
`keel plan list`). Never re-create an approved plan and apply the new one
without showing it again. On `terminal_approval_required` (21) give the
person the exact `apply` command to run in their own terminal.

### 5. Verify and report

```sh
keel get deployments <svc> --limit 3      # the new deployment and its status
keel get service <svc>                    # status
keel get logs <svc> [--container web] --since 5m
```

Env, Compose and mount changes take effect on the next deploy; with
`--redeploy` that deploy is part of the plan. Report what ran, what it
returned and what you checked.

## Change env variables

Prefer `env-patch` — it touches only the keys named. Values come from, in
order: the environment variable `$KEEL_SET_<KEY>` of the `keel` process (an
explicit prefix, so an inherited `$KEY` is never used), a hidden prompt (only
at a terminal), or stdin when there is exactly one `--set`. Never from an
argument. Empty values are refused (`refused`); remove a key with `--unset`.
The plan summary says where each value came from (`value_sources`).

- **The value is a secret** (token, password, DSN with credentials): it must
  not pass through you. Either give the person the command to run in their
  own terminal, where keel prompts without echo:

  ```sh
  keel plan env-patch shop/production/api --set STRIPE_KEY --redeploy
  ```

  then continue from the `plan_id` they paste back (`keel plan show <id>`);
  or have them write the value to an owner-only file and use
  `--set-from-file STRIPE_KEY=/abs/path` without reading that file.
- **The value is not secret** and the person stated it (`LOG_LEVEL=debug`):
  pass it on stdin for a single `--set`, never as an argument to keel:

  ```sh
  printf '%s' 'debug' | keel plan env-patch shop/production/api --set LOG_LEVEL --json
  ```

- **The value already lives in another service** (the staging API key, an
  RSA key another service uses): copy it, never read it.

  ```sh
  keel plan env-copy --from shop/staging/api --to shop/production/api --key STRIPE_KEY --json
  keel env diff shop/staging/api shop/production/api --key STRIPE_KEY --json   # after apply: equal
  ```

  `--key SRC:DEST` renames it; `--overwrite` is needed when the destination
  already has another value — say so when you show the plan. Never use
  `get env --write-to` plus `env-patch` for this: the value would pass
  through a file you handle.
- `$KEEL_SET_<KEY>` wins over stdin; check `value_sources` in the plan says
  what you expect before showing it for approval.
- `--unset KEY` fails if the key does not exist; `get env <svc>` first.
- Every env plan backs up the current env (`keel get env-backups <svc>`) and
  is refused with `drift` if the env changed after planning.

## Edit a Compose

```sh
keel get compose --service <svc> --write-to /abs/new/compose.yaml   # owner-only file; must not exist yet
# edit the file (it may contain secrets: change only what was asked, never print it)
keel compose diff <svc> --file /abs/new/compose.yaml               # sanitized diff to show the person
keel plan compose-update --service <svc> --file /abs/new/compose.yaml [--redeploy]
```

Show the sanitized diff with the plan summary. On `drift` read the remote
again, redo the edit on the new content, plan again and ask again.

## Errors

With `--json`, or without a terminal, failures print
`{"ok": false, "error": {"kind", "exit_code", "message", "details"}}`.
Branch on `kind`, not on the message:

| kind | exit | What to do |
| --- | --- | --- |
| `error` | 1 | Report the message |
| `config` | 2 | Missing login, org or Dokploy key: point to Setup; never ask for a key in the chat |
| `target_unmapped` / `target_ambiguous` / `target_unknown` | 3 | Show the instances or candidates and ask |
| `service_not_found` | 4 | `keel get services <filter>` and propose the closest names |
| `service_ambiguous` | 5 | Show `details.candidates` and ask (for logs of a Compose: pass `--container`) |
| `network` | 10 | `keel doctor`; a private panel that does not resolve usually means the VPN is off. No retry loops |
| `auth` | 11 | Credential rejected: the person renews it. Never paste keys into the chat |
| `api` | 12 | Report it; `keel api` lists what this panel answers |
| `refused` | 20 | Policy said no. Explain; do not look for a way around it |
| `terminal_approval_required` | 21 | Give the person the `apply` command to run themselves |
| `approval_mismatch` | 22 | `keel plan show <id>` and apply with that plan's token |
| `plan_unavailable` | 23 | Expired, applied or unknown: plan again and ask again |
| `drift` | 24 | Remote changed: read again, plan again, ask again |
| `keel_managed` | 25 | Use `keel deploy -s <details.scope> -v …` / `keel rollback`; never change the tag variable |
| `keel_unreachable` | 26 | Report it; `keel doctor`. `--not-keel-managed` only if the person confirms it is not a scope |
| `git_state` | 27 | Report why the version cannot be created; fixing git is the person's call |
| `ci_failed` | 28 | The deploy ended `ci_failed`, `deploy_failed` or `expired`: diagnose (above). With `--rollback-on-failure`, `details.rollback` says whether the rollback worked |
| `unauthorized` | 29 | keel rejected the personal token or requires one: the person creates one in the admin («Tokens de API») and runs `keel login --token` themselves |
| `cancelled` | 30 | Someone said no, or waiting stopped; the deploy may still be running: `keel deploys <id>` |
| `locked` | 31 | The scope is frozen: report the reason; only the person decides to `keel unlock` |
| `forbidden` | 33 | Your role can't do that on that app/scope (`keel whoami` shows role and grants): report it; a keel admin grants access |
| `missing_input` | 32 | A flag is missing and there is no terminal to ask: add it (ask the person for its value if needed) |

Details and examples: [references/errors.md](references/errors.md).

## Setup (for the person)

Installing or updating the binary (`keel update`), connecting an organization
(`keel login`, `keel use`), linking a repo (`keel init`), installing these
skills and the optional Dokploy access are the person's steps: see
[references/setup.md](references/setup.md). Offer the commands; do not run
installs, logins or `init` unasked, and never read their credential files.
