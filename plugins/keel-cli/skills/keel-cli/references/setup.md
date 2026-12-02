# keel setup (for the person)

Install or update the binary. `keel update` downloads the latest release of
the platform's binary from GitHub Releases (`reitmas32/keel`) and checks it
against the release's `SHA256SUMS`; `keel update --check` only reports. For
a first install, download the asset for the platform from the latest release
and verify it:

| Platform | Asset |
| --- | --- |
| Linux x86_64 / arm64 | `keel-x86_64-unknown-linux-musl` / `keel-aarch64-unknown-linux-musl` |
| macOS Intel / Apple silicon | `keel-x86_64-apple-darwin` / `keel-aarch64-apple-darwin` |
| Windows x86_64 / arm64 | `keel-x86_64-pc-windows-msvc.exe` / `keel-aarch64-pc-windows-msvc.exe` |

```sh
base=https://github.com/reitmas32/keel/releases/latest/download
asset=keel-aarch64-apple-darwin
curl -fsSLO "$base/$asset" && curl -fsSLO "$base/SHA256SUMS"
grep " $asset\$" SHA256SUMS | shasum -a 256 -c -     # sha256sum -c on Linux
install -m 755 "$asset" ~/.local/bin/keel
```

Downloading and installing a binary is the person's decision: offer these
commands, do not run them unasked.

Connect a keel organization (the person runs it; it asks for the personal
token without echo, or reads `KEEL_TOKEN`):

```sh
keel login --org github.com:<org> --api-url https://keel.example.com/api
keel use github.com:<org>          # switch the active org (~/.keel/current)
```

When the server sets `KEEL_API_AUTH=required`, every keel command needs that
token; deploys record who asked for them (`requestedBy`).

Link a repo to keel: `keel init` does it end to end and can be re-run safely.
It creates the app in keel (admin role), links scopes (`--scope prod=<dokploy
id or url>`, repeatable; at a terminal it offers Dokploy's services), stores
the app's CI token as the `DEPLOY_API_TOKEN` secret through `gh` (by stdin —
the token never reaches the terminal, the conversation or the JSON;
`--secret <NAME>` picks another secret), sets the `KEEL_API_URL` variable,
writes `.github/workflows/keel-release.yml`, and with `--pr` opens a PR from
branch `keel/init`. `KEEL_API_URL` is the URL GitHub's runners reach:
`--ci-api-url <url>` sets it (e.g. a public gateway in front of an internal
keel; `keel login --ci-api-url` saves one for the whole org); without the flag
a value the repo already has is kept — never "fix" it to the internal API URL.
A repo whose own release workflow already reports to keel (calls `/ci-result`
or has a `notify-keel` job, e.g. `.github/workflows/main.yml`) gets no
`keel-release.yml`; `--workflow` writes it anyway — don't, unless asked. Without a terminal it needs `-y` to
create the app. `--rotate-token` replaces the CI token and the secret in one
step (confirm with the person first: it invalidates the token the CI uses).
It stops before creating anything if `gh` is missing or logged out; never use
`--no-github --show-token` for someone (that prints the token). `keel init
--check --json` only audits. Report its ▲ warnings: an API host GitHub can't
reach (VPN, `.internal`) means deploys wait for a CI result that never comes.

Install these skills elsewhere: `keel skills add keel-cli` (this repo, for
Claude Code, Codex and Copilot), `-g` for the user, `keel skills update`.

Dokploy access is optional (without it `get`, `plan`, `apply` and `backup`
fail with `config`). One owner-only file per instance in
`~/.keel/dokploy/instances/<org>.env` (chmod 600) with `DOKPLOY_URL`,
`DOKPLOY_API_KEY` and `DOKPLOY_PATHS`. keel still reads an old
`~/.config/dokploy-agent` until `keel config migrate` (`--dry-run` first)
moves it. Check with `keel config check`, `keel targets` and `keel doctor`.
The person edits these files; you never read or print them.
