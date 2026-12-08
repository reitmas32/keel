//! End to end: the real `keel` binary against a fake keel server, a fake
//! Dokploy and a local git remote standing in for GitHub.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

struct World {
    _root: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    xdg: PathBuf,
    repo: PathBuf,
    outside: PathBuf,
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A repo whose origin reads as github.com:acme/app but pushes to a local bare repo.
fn world(keel_url: &str) -> World {
    let root = tempfile::tempdir().unwrap();
    // macOS needs the canonical /private/var path; on Windows canonicalize gives a
    // \\?\ verbatim path that git can't use.
    let base = if cfg!(windows) {
        root.path().to_path_buf()
    } else {
        root.path().canonicalize().unwrap()
    };
    let bare = base.join("origin.git");
    let repo = base.join("app");
    let outside = base.join("elsewhere");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    git(
        &base,
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            bare.to_str().unwrap(),
        ],
    );
    git(&repo, &["init", "--quiet", "-b", "main"]);
    git(&repo, &["config", "user.name", "Ana"]);
    git(&repo, &["config", "user.email", "ana@example.com"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "tag.gpgsign", "false"]);
    git(
        &repo,
        &["remote", "add", "origin", "git@github.com:acme/app.git"],
    );
    git(
        &repo,
        &[
            "config",
            &format!(
                "url.{}.insteadOf",
                bare.display().to_string().replace('\\', "/")
            ),
            "git@github.com:acme/app.git",
        ],
    );
    std::fs::write(repo.join("README.md"), "app\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "init"]);
    git(&repo, &["push", "--quiet", "-u", "origin", "main"]);

    let home = base.join("keel-home");
    let org = home.join(if cfg!(windows) {
        "github.com_acme"
    } else {
        "github.com:acme"
    });
    std::fs::create_dir_all(&org).unwrap();
    std::fs::write(
        org.join("config.json"),
        json!({"org": "github.com:acme", "apiUrl": keel_url}).to_string(),
    )
    .unwrap();
    std::fs::write(home.join("current"), "github.com:acme\n").unwrap();
    World {
        state: base.join("state"),
        xdg: base.join("xdg"),
        _root: root,
        home,
        repo,
        outside,
    }
}

impl World {
    fn keel(&self, cwd: &Path, args: &[&str]) -> Output {
        self.keel_env(cwd, args, &[])
    }

    fn keel_env(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(cwd, args, env).output().unwrap()
    }

    /// `keel` with `input` on its stdin.
    fn keel_input(&self, cwd: &Path, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        let mut child = self
            .command(cwd, args, &[])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn command(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_keel"));
        command
            .args(args)
            .arg("--state-dir")
            .arg(&self.state)
            .current_dir(cwd)
            .env("KEEL_HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NO_COLOR", "1")
            .env_remove("KEEL_TARGET")
            .env_remove("KEEL_ORG")
            .env_remove("KEEL_CONFIG");
        for (key, value) in env {
            command.env(key, value);
        }
        command
    }

    /// A Dokploy instance file for `url`, owner-only as keel requires.
    fn dokploy(&self, url: &str) {
        let dir = self.home.join("dokploy").join("instances");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("acme.env");
        std::fs::write(
            &file,
            format!("DOKPLOY_URL={url}\nDOKPLOY_API_KEY=test-key-123\nDOKPLOY_ALLOW_HTTP=true\nDOKPLOY_DEFAULT=true\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for d in [self.home.join("dokploy"), dir.clone()] {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn deploy_json(id: &str, tag: &str, sha: &str, status: &str) -> Value {
    json!({
        "id": id, "repo": "acme/app", "tag": tag, "sha": sha, "scope": "stg", "service": "stg",
        "status": status, "error": null,
        "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-11-01T10:01:00Z",
        "finishedAt": if status == "deployed" { json!("2026-11-01T10:01:00Z") } else { Value::Null },
    })
}

fn scope_list() -> Value {
    json!([{
        "alias": "stg", "kind": "compose", "tagVariable": null, "dokployId": "cmp1",
        "dokployName": "Shop/production/web", "current": null, "last": null
    }])
}

/// What `GET /repos/acme/app/scopes` answers from v0.7.0 on.
fn scope_json() -> Value {
    json!({"repo": "acme/app", "scopes": scope_list(), "services": scope_list()})
}

async fn fake_keel() -> MockServer {
    let keel = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/scopes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(scope_json()))
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/versions"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            ResponseTemplate::new(201).set_body_json(json!({
                "repo": body["repo"], "tag": body["tag"], "sha": body["sha"], "branch": body["branch"],
                "createdByName": body["createdByName"], "createdByEmail": body["createdByEmail"],
                "createdAt": "2026-11-01T10:00:00Z", "ciStatus": "pending", "ciFinishedAt": null, "runUrl": null
            }))
        })
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/deploys"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            ResponseTemplate::new(201).set_body_json(deploy_json(
                "d00000000001",
                body["tag"].as_str().unwrap(),
                body["sha"].as_str().unwrap(),
                "waiting_ci",
            ))
        })
        .mount(&keel)
        .await;
    keel
}

#[tokio::test]
async fn versions_deploys_and_rollbacks_go_through_keel() {
    let keel = fake_keel().await;
    let w = world(&keel.uri());

    // create-version tags, pushes, registers and deploys that exact version.
    let out = w.keel(
        &w.repo,
        &["create-version", "v1.0.0", "-d", "stg", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let created = json_of(&out);
    assert_eq!(created["tag"], "v1.0.0");
    assert_eq!(created["deploy"]["tag"], "v1.0.0");
    let sha = created["sha"].as_str().unwrap().to_owned();
    let requests = keel.received_requests().await.unwrap();
    let register = requests
        .iter()
        .find(|r| r.url.path() == "/versions")
        .unwrap();
    let register: Value = serde_json::from_slice(&register.body).unwrap();
    assert_eq!(register["createdByEmail"], "ana@example.com");
    assert_eq!(register["branch"], "main");

    // The same version again is refused before touching anything.
    let again = w.keel(&w.repo, &["create-version", "v1.0.0", "--json"]);
    assert_eq!(
        again.status.code(),
        Some(27),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
    assert_eq!(json_of(&again)["error"]["kind"], "git_state");

    // A typo in the scope does not burn a version number.
    let typo = w.keel(
        &w.repo,
        &["create-version", "v1.0.1", "-d", "prod", "--json"],
    );
    assert_eq!(typo.status.code(), Some(1));
    let tags = Command::new("git")
        .args(["ls-remote", "--tags", "origin"])
        .current_dir(&w.repo)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&tags.stdout).contains("v1.0.1"));

    // deploy -r picks the highest version whose CI passed.
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/versions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"versions": [{
                "repo": "acme/app", "tag": "v1.0.0", "sha": sha, "branch": "main",
                "createdByName": "Ana", "createdByEmail": "ana@example.com",
                "createdAt": "2026-11-01T10:00:00Z", "ciStatus": "success",
                "ciFinishedAt": "2026-11-01T10:02:00Z", "runUrl": null
            }]})),
        )
        .mount(&keel)
        .await;
    let out = w.keel(&w.repo, &["deploy", "-r", "-s", "stg", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["deploy"]["tag"], "v1.0.0");

    // Without a terminal, missing choices are errors, not prompts.
    let out = w.keel(&w.repo, &["deploy", "-s", "stg"]);
    assert_eq!(out.status.code(), Some(32));
    assert_eq!(json_of(&out)["error"]["kind"], "missing_input");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Sin terminal interactiva"));

    // rollback goes back to the previous deployed version, with its commit.
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/deploys"))
        .and(query_param("scope", "stg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deploys": [
            deploy_json("d3", "v1.1.0", "bbbbbbb", "deployed"),
            deploy_json("d2", "v1.0.5", "ccccccc", "deploy_failed"),
            deploy_json("d1", "v1.0.0", &sha, "deployed"),
        ]})))
        .mount(&keel)
        .await;
    let out = w.keel(&w.repo, &["rollback", "-s", "stg", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(32),
        "rollback without -y and without a terminal"
    );
    let out = w.keel(&w.repo, &["rollback", "--scope", "stg", "-y", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let rolled = json_of(&out);
    assert_eq!(rolled["to"]["tag"], "v1.0.0");
    assert_eq!(
        (&rolled["scope"], &rolled["service"]),
        (&json!("stg"), &json!("stg"))
    );
    assert_eq!(rolled["deploy"]["scope"], "stg");
    assert_eq!(rolled["deploy"]["sha"], sha.as_str());

    // scopes renders a table for people; errors from another org are explicit.
    let out = w.keel(&w.repo, &["scopes"]);
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(
        table.contains("stg") && table.contains("Shop/production/web"),
        "{table}"
    );
    let out = w.keel(&w.repo, &["--org", "github.com:other", "scopes", "--json"]);
    assert_eq!(out.status.code(), Some(2));
}

async fn fake_dokploy() -> MockServer {
    let dokploy = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/project.all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "projectId": "p1", "name": "Shop",
            "environments": [{"environmentId": "e1", "name": "production",
                "compose": [{"composeId": "cmp1", "name": "web", "appName": "shop-web-abc", "composeStatus": "done"}]}]
        }])))
        .mount(&dokploy)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/compose.one"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "composeId": "cmp1", "name": "web", "appName": "shop-web-abc", "composeStatus": "done",
            "env": "DOCKER_TAG=v1.0.0\nTOKEN=old-secret-value\n",
            "composeFile": "services:\n  web:\n    image: app:${DOCKER_TAG}\n",
            "sourceType": "raw", "mounts": [], "domains": []
        })))
        .mount(&dokploy)
        .await;
    for procedure in [
        "compose.saveEnvironment",
        "compose.redeploy",
        "compose.deploy",
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/api/{procedure}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .mount(&dokploy)
            .await;
    }
    dokploy
}

#[tokio::test]
async fn dokploy_plans_respect_keel_scopes() {
    let keel = fake_keel().await;
    let dokploy = fake_dokploy().await;
    let w = world(&keel.uri());
    w.dokploy(&dokploy.uri());

    // A keel scope is deployed with keel, not with a Dokploy plan.
    let out = w.keel(&w.repo, &["plan", "deploy", "Shop/production/web"]);
    assert_eq!(
        out.status.code(),
        Some(25),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let error = json_of(&out);
    assert_eq!(error["error"]["kind"], "keel_managed");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("keel deploy -s stg")
    );

    // Nor can an env change move its tag variable.
    let out = w.keel_env(
        &w.repo,
        &["plan", "env-patch", "web", "--set", "DOCKER_TAG"],
        &[("KEEL_SET_DOCKER_TAG", "v9.9.9")],
    );
    assert_eq!(
        out.status.code(),
        Some(25),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    // An inherited $TOKEN is never used, and an empty value is refused.
    let out = w.keel_env(
        &w.repo,
        &["plan", "env-patch", "web", "--set", "TOKEN"],
        &[("TOKEN", "inherited")],
    );
    assert_eq!(
        out.status.code(),
        Some(20),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        json_of(&out)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("vacío")
    );

    // Other variables change, with lengths only in the plan, and redeploy in the same plan.
    let out = w.keel_env(
        &w.repo,
        &["plan", "env-patch", "web", "--set", "TOKEN", "--redeploy"],
        &[("KEEL_SET_TOKEN", "brand-new-secret")],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let plan = json_of(&out);
    let shown = plan.to_string();
    assert!(
        !shown.contains("brand-new-secret") && !shown.contains("old-secret-value"),
        "{shown}"
    );
    assert_eq!(plan["changes"]["key_changes"]["changed"][0]["key"], "TOKEN");
    assert_eq!(
        plan["changes"]["key_changes"]["value_sources"]["TOKEN"],
        "env"
    );
    assert_eq!(
        plan["operation"],
        "compose.saveEnvironment+compose.redeploy"
    );
    assert!(plan["keel"].as_str().unwrap().contains("scope stg"));

    // A wrong token never applies; the right one applies once.
    let id = plan["plan_id"].as_str().unwrap().to_owned();
    let token = plan["approval_token_sha256"].as_str().unwrap().to_owned();
    let wrong = w.keel(&w.repo, &["apply", "--plan", &id, "--approve", "nope"]);
    assert_eq!(wrong.status.code(), Some(22));
    let applied = w.keel(&w.repo, &["apply", "--plan", &id, "--approve", &token]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stdout)
    );
    let applied = json_of(&applied);
    assert_eq!(applied["redeploy"]["ok"], true);
    assert!(applied["previous_env_backup"].as_str().is_some());
    let again = w.keel(&w.repo, &["apply", "--plan", &id, "--approve", &token]);
    assert_eq!(again.status.code(), Some(23));

    let requests = dokploy.received_requests().await.unwrap();
    let saved = requests
        .iter()
        .find(|r| r.url.path() == "/api/compose.saveEnvironment")
        .unwrap();
    let saved: Value = serde_json::from_slice(&saved.body).unwrap();
    assert_eq!(saved["env"], "DOCKER_TAG=v1.0.0\nTOKEN=brand-new-secret\n");
    assert!(
        requests
            .iter()
            .any(|r| r.url.path() == "/api/compose.redeploy")
    );
    assert!(
        requests
            .iter()
            .all(|r| r.headers.get("x-api-key").unwrap() == "test-key-123")
    );

    // The backup is listed and can be restored with a plan.
    let backups = json_of(&w.keel(&w.repo, &["get", "env-backups", "Shop/production/web"]));
    assert_eq!(backups["backups"].as_array().unwrap().len(), 1);

    // Outside a keel repo the Dokploy plan goes ahead, noting keel was not asked.
    let out = w.keel(&w.outside, &["plan", "deploy", "web"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        json_of(&out)["keel"]
            .as_str()
            .unwrap()
            .contains("no verificado")
    );

    // plan prune removes nothing pending by default.
    let pruned = json_of(&w.keel(&w.outside, &["plan", "prune"]));
    assert_eq!(pruned["pending_kept"], 1);

    // status joins keel's view with what Dokploy says about each scope.
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions": []})))
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/deploys"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deploys": []})))
        .mount(&keel)
        .await;
    let status = w.keel(&w.repo, &["status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
    let status = json_of(&status);
    assert_eq!(status["scopes"][0]["scope"], "stg");
    assert_eq!(status["scopes"][0]["dokploy_status"], "done");
}

async fn mount_setup_script(dokploy: &MockServer, script: &str) {
    Mock::given(method("GET"))
        .and(path("/api/server.all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"serverId": "srv-dev2", "name": "dev2", "ipAddress": "203.0.113.7", "port": 22},
            {"serverId": "srv-other", "name": "other", "ipAddress": "203.0.113.8", "port": 22}
        ])))
        .mount(dokploy)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/server.getDefaultCommand"))
        .and(query_param("serverId", "srv-dev2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(script)))
        .mount(dokploy)
        .await;
}

#[tokio::test]
async fn setup_server_plans_and_refuses_a_changed_script() {
    let keel = fake_keel().await;
    let dokploy = MockServer::start().await;
    mount_setup_script(&dokploy, "#!/bin/bash\ninstall docker v1\n").await;
    let w = world(&keel.uri());
    w.dokploy(&dokploy.uri());
    let key = w.outside.join("id_dev2");
    std::fs::write(&key, "not a real key").unwrap();
    let key = key.to_str().unwrap();

    // --host only confirms the IP Dokploy has.
    let out = w.keel(
        &w.outside,
        &[
            "plan",
            "setup-server",
            "--server",
            "dev2",
            "--ssh-key",
            key,
            "--host",
            "198.51.100.1",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(20),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let out = w.keel(
        &w.outside,
        &[
            "plan",
            "setup-server",
            "--server",
            "DEV2",
            "--ssh-key",
            key,
            "--host",
            "203.0.113.7",
            "--swarm-advertise",
            "tailscale",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let plan = json_of(&out);
    assert_eq!(plan["operation"], "server.setup (ssh)");
    let changes = &plan["changes"];
    assert_eq!(changes["server_id"], "srv-dev2");
    assert_eq!(changes["host"], "203.0.113.7");
    assert_eq!(changes["ssh_user"], "opsadmin");
    assert_eq!(changes["swarm_advertise"], "tailscale");
    assert_eq!(changes["script_lines"], 2);
    assert!(!plan.to_string().contains("install docker"));

    // Dokploy now hands out another script: the apply is refused before SSH.
    dokploy.reset().await;
    mount_setup_script(&dokploy, "#!/bin/bash\ninstall docker v2\n").await;
    let id = plan["plan_id"].as_str().unwrap();
    let token = plan["approval_token_sha256"].as_str().unwrap();
    let out = w.keel(&w.outside, &["apply", "--plan", id, "--approve", token]);
    assert_eq!(
        out.status.code(),
        Some(24),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["error"]["kind"], "drift");
    // Refused before it was claimed: still pending.
    let shown = w.keel(&w.outside, &["plan", "show", id]);
    assert_eq!(json_of(&shown)["status"], "pending");
}

/// Answers `compose.create` of volume-copy with an id per temporary Compose.
struct TemporaryComposes;
impl wiremock::Respond for TemporaryComposes {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let role = if body["name"].as_str().unwrap().ends_with("-src") {
            "src"
        } else {
            "dst"
        };
        ResponseTemplate::new(200).set_body_json(
            json!({"composeId": format!("t-{role}"), "appName": format!("tmp-{role}")}),
        )
    }
}

async fn volume_copy_dokploy() -> MockServer {
    let dokploy = MockServer::start().await;
    let get = |route: &str| Mock::given(method("GET")).and(path(format!("/api/{route}")));
    get("project.all")
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"projectId": "p1", "name": "ops", "environments": [{"environmentId": "e-ops", "name": "production",
              "compose": [{"composeId": "c-src", "name": "loki", "appName": "ops-loki-aaa", "composeStatus": "done", "serverId": "srv-ops"}]}]},
            {"projectId": "p2", "name": "mon", "environments": [{"environmentId": "e-mon", "name": "production",
              "compose": [{"composeId": "c-dst", "name": "loki", "appName": "mon-loki-bbb", "composeStatus": "idle"}]}]}
        ])))
        .mount(&dokploy)
        .await;
    get("server.all")
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"serverId": "srv-ops", "name": "OPS"}])),
        )
        .mount(&dokploy)
        .await;
    let file = "services:\n  loki:\n    image: grafana/loki\n    volumes: [\"loki-data:/loki\"]\nvolumes:\n  loki-data: {}\n";
    for (id, app, env, server) in [
        ("c-src", "ops-loki-aaa", "e-ops", json!("srv-ops")),
        ("c-dst", "mon-loki-bbb", "e-mon", Value::Null),
        ("t-src", "tmp-src", "e-ops", json!("srv-ops")),
        ("t-dst", "tmp-dst", "e-mon", Value::Null),
    ] {
        get("compose.one")
            .and(query_param("composeId", id))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "composeId": id, "name": id, "appName": app, "composeStatus": "done",
                "environmentId": env, "serverId": server, "composeFile": file, "sourceType": "raw"
            })))
            .mount(&dokploy)
            .await;
    }
    // The source runs at the first plan, then it is stopped.
    get("docker.getContainersByAppNameMatch")
        .and(query_param("appName", "ops-loki-aaa"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!([{"containerId": "a1", "name": "ops-loki-aaa-loki-1", "state": "running"}]),
        ))
        .up_to_n_times(1)
        .mount(&dokploy)
        .await;
    for (app, state) in [
        ("ops-loki-aaa", "exited"),
        ("tmp-src", "running"),
        ("tmp-dst", "running"),
    ] {
        get("docker.getContainersByAppNameMatch")
            .and(query_param("appName", app))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!([{"containerId": format!("{app}-id"), "name": format!("{app}-copy-1"), "state": state}]),
            ))
            .mount(&dokploy)
            .await;
    }
    get("docker.getContainersByAppNameMatch")
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&dokploy)
        .await;
    for (id, log) in [
        (
            "t-src",
            "2026-12-07T10:00:00.000000000Z fetch https://dl-cdn.alpinelinux.org/x\nKEEL_VOLCOPY stats files=3 dirs=2 links=0 bytes=42\nKEEL_VOLCOPY listening port=39871\nKEEL_VOLCOPY done\n",
        ),
        (
            "t-dst",
            "KEEL_VOLCOPY retry 1\nKEEL_VOLCOPY stats files=3 dirs=2 links=0 bytes=42\nKEEL_VOLCOPY done\n",
        ),
    ] {
        get("compose.readLogs")
            .and(query_param("composeId", id))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(log)))
            .mount(&dokploy)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/compose.create"))
        .respond_with(TemporaryComposes)
        .mount(&dokploy)
        .await;
    for route in ["compose.update", "compose.deploy", "compose.stop"] {
        Mock::given(method("POST"))
            .and(path(format!("/api/{route}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
            .mount(&dokploy)
            .await;
    }
    dokploy
}

fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_containing(&path, needle));
        } else if std::fs::read_to_string(&path).is_ok_and(|text| text.contains(needle)) {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn volume_copy_moves_a_volume_through_temporary_composes() {
    let dokploy = volume_copy_dokploy().await;
    let keel = fake_keel().await;
    let w = world(&keel.uri());
    w.dokploy(&dokploy.uri());
    let plan_args = [
        "plan",
        "volume-copy",
        "--from",
        "ops/production/loki",
        "--from-volume",
        "loki-data",
        "--to",
        "mon/production/loki",
        "--to-volume",
        "loki-data",
        "--source-address",
        "100.82.86.47",
        "--json",
    ];

    // A running source is refused at plan time.
    let out = w.keel(&w.outside, &plan_args);
    assert_eq!(out.status.code(), Some(20), "{}", stdout_of(&out));
    assert_eq!(
        json_of(&out)["error"]["details"]["running"],
        json!(["ops-loki-aaa-loki-1"])
    );

    let out = w.keel(&w.outside, &plan_args);
    assert!(out.status.success(), "{}", stdout_of(&out));
    let plan = json_of(&out);
    assert_eq!(plan["operation"], "volume.copy (composes temporales)");
    let changes = &plan["changes"];
    assert_eq!(changes["from"]["server"], "OPS");
    assert_eq!(changes["from"]["docker_volume"], "ops-loki-aaa_loki-data");
    assert_eq!(changes["to"]["server"], "panel (host de Dokploy)");
    assert_eq!(changes["to"]["docker_volume"], "mon-loki-bbb_loki-data");
    assert_eq!(changes["source_address"], "100.82.86.47:39871");
    let id = plan["plan_id"].as_str().unwrap().to_owned();
    let short = id.replace('-', "")[..8].to_owned();
    assert_eq!(
        changes["temporary_composes"],
        json!([
            format!("volcopy-{short}-src"),
            format!("volcopy-{short}-dst")
        ])
    );

    let token = plan["approval_token_sha256"].as_str().unwrap().to_owned();
    let applied = w.keel(
        &w.outside,
        &["apply", "--plan", &id, "--approve", &token, "--json"],
    );
    assert!(applied.status.success(), "{}", stdout_of(&applied));
    let result = json_of(&applied);
    assert_eq!(result["verified"]["match"], true);
    assert_eq!(result["verified"]["destination"]["bytes"], 42);
    assert_eq!(result["cleanup"][0]["stopped"], true);
    assert_eq!(result["cleanup"][1]["env_cleared"], true);

    let requests = dokploy.received_requests().await.unwrap();
    let bodies = |route: &str| -> Vec<Value> {
        requests
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == format!("/api/{route}"))
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    };
    let created = bodies("compose.create");
    assert_eq!(created.len(), 2);
    assert_eq!(created[0]["serverId"], "srv-ops");
    assert_eq!(created[0]["environmentId"], "e-ops");
    assert!(created[1].get("serverId").is_none());
    assert!(
        created[0]["composeFile"]
            .as_str()
            .unwrap()
            .contains("100.82.86.47:39871:39871")
    );
    let updates = bodies("compose.update");
    let key = updates[0]["env"]
        .as_str()
        .unwrap()
        .strip_prefix("KEEL_VOLCOPY_KEY=")
        .unwrap()
        .to_owned();
    assert_eq!(key.len(), 64);
    assert_eq!(updates[1]["env"], format!("KEEL_VOLCOPY_KEY={key}"));
    // Both temporaries are stopped and their env emptied at the end.
    assert_eq!(bodies("compose.stop").len(), 2);
    assert_eq!(updates.iter().filter(|u| u["env"] == "").count(), 2);
    let deploys: Vec<String> = bodies("compose.deploy")
        .iter()
        .map(|b| b["composeId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(deploys, ["t-src", "t-dst"]);
    // The key never reaches the output, the plan files or the audit log.
    assert!(!stdout_of(&applied).contains(&key));
    for created in &created {
        assert!(!created["composeFile"].as_str().unwrap().contains(&key));
    }
    assert!(files_containing(&w.state, &key).is_empty());
    assert!(files_containing(&w.home, &key).is_empty());
    // Applied once.
    let again = w.keel(&w.outside, &["apply", "--plan", &id, "--approve", &token]);
    assert!(!again.status.success());
}

#[tokio::test]
async fn dokploy_needs_a_config_but_keel_commands_do_not() {
    let keel = fake_keel().await;
    let w = world(&keel.uri());
    let out = w.keel(&w.repo, &["get", "services"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        json_of(&out)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("instances")
    );
    let out = w.keel(&w.repo, &["scopes", "--json"]);
    assert!(out.status.success());
}

/// Commits `file` with `message` and pushes it with tag `tag`; returns its sha.
fn commit_and_tag(w: &World, file: &str, message: &str, tag: &str) -> String {
    std::fs::write(w.repo.join(file), message).unwrap();
    git(&w.repo, &["add", "."]);
    git(&w.repo, &["commit", "--quiet", "-m", message]);
    git(&w.repo, &["tag", tag]);
    git(&w.repo, &["push", "--quiet", "origin", "main", tag]);
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&w.repo)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn deploy_on(id: &str, service: &str, tag: &str, sha: &str, status: &str) -> Value {
    let mut deploy = deploy_json(id, tag, sha, status);
    deploy["scope"] = json!(service);
    deploy["service"] = json!(service);
    deploy
}

#[tokio::test]
async fn tokens_and_locks() {
    let keel = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/whoami"))
        .and(header("authorization", "Bearer keel_pat_ok"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"name": "ana", "auth": "required"})),
        )
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/whoami"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": "Token inválido."})))
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/scopes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(scope_json()))
        .mount(&keel)
        .await;
    Mock::given(method("PUT"))
        .and(path("/repos/acme/app/scopes/stg/lock"))
        .and(body_partial_json(json!({"reason": "incidente"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "alias": "stg", "reason": "incidente", "lockedBy": "ana", "createdAt": "2026-11-09T10:00:00Z"
        })))
        .mount(&keel)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/scopes/stg/lock"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "wasLocked": true})),
        )
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/deploys"))
        .respond_with(ResponseTemplate::new(423).set_body_json(json!({
            "error": "El scope stg está bloqueado: incidente (por ana, 09/11/26). Desbloquéalo con `keel unlock -s stg`."
        })))
        .mount(&keel)
        .await;
    let w = world(&keel.uri());
    let login = |token: &str| {
        w.keel(
            &w.repo,
            &[
                "login",
                "--org",
                "github.com:acme",
                "--api-url",
                &keel.uri(),
                "--token",
                token,
                "--json",
            ],
        )
    };

    // A rejected token is not saved.
    let out = login("keel_pat_bad");
    assert_eq!(
        out.status.code(),
        Some(29),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["error"]["kind"], "unauthorized");
    let out = login("keel_pat_ok");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["user"], "ana");
    let org_dir = w.home.join(if cfg!(windows) {
        "github.com_acme"
    } else {
        "github.com:acme"
    });
    let saved = std::fs::read_to_string(org_dir.join("config.json")).unwrap();
    assert!(saved.contains("keel_pat_ok"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(org_dir.join("config.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Every request carries it; KEEL_TOKEN wins over the saved one.
    assert!(w.keel(&w.repo, &["scopes", "--json"]).status.success());
    let out = w.keel_env(
        &w.repo,
        &["scopes", "--json"],
        &[("KEEL_TOKEN", "keel_pat_env")],
    );
    assert!(out.status.success());
    let requests = keel.received_requests().await.unwrap();
    let auth: Vec<&str> = requests
        .iter()
        .filter(|r| r.url.path() == "/repos/acme/app/scopes")
        .map(|r| r.headers.get("authorization").unwrap().to_str().unwrap())
        .collect();
    assert_eq!(auth, ["Bearer keel_pat_ok", "Bearer keel_pat_env"]);

    // lock, a refused deploy, unlock.
    let out = w.keel(&w.repo, &["lock", "-s", "stg", "-m", "incidente", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["lock"]["lockedBy"], "ana");
    let out = w.keel(&w.repo, &["lock", "-s", "stg", "--json"]);
    assert_eq!(out.status.code(), Some(32));
    commit_and_tag(&w, "a.txt", "feat: a", "v1.0.0");
    let out = w.keel(&w.repo, &["deploy", "-s", "stg", "-v", "v1.0.0", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(31),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["error"]["kind"], "locked");
    let out = w.keel(&w.repo, &["unlock", "-s", "stg", "--json"]);
    assert!(out.status.success());
    assert_eq!(json_of(&out)["wasLocked"], true);
}

#[tokio::test]
async fn promote_changes_and_rollback_on_failure() {
    let keel = MockServer::start().await;
    let w = world(&keel.uri());
    let old = commit_and_tag(&w, "a.txt", "feat: base", "v1.0.0");
    let new = commit_and_tag(&w, "b.txt", "feat: login (#7)", "v1.1.0");
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/scopes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"repo": "acme/app", "scopes": [
                {"alias": "stg", "kind": "compose", "dokployId": "c1",
                 "current": deploy_on("s1", "stg", "v1.1.0", &new, "deployed"), "last": null},
                {"alias": "prod", "kind": "compose", "dokployId": "c2",
                 "current": deploy_on("p1", "prod", "v1.0.0", &old, "deployed"), "last": null},
            ]}),
        ))
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/deploys"))
        .and(query_param("scope", "prod"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deploys": [
            deploy_on("p1", "prod", "v1.0.0", &old, "deployed"),
        ]})))
        .mount(&keel)
        .await;
    // v1.1.0 fails in Dokploy; going back to v1.0.0 works.
    Mock::given(method("POST"))
        .and(path("/deploys"))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let tag = body["tag"].as_str().unwrap();
            let id = if tag == "v1.1.0" {
                "dnew0000"
            } else {
                "drb00000"
            };
            ResponseTemplate::new(201).set_body_json(deploy_on(
                id,
                "prod",
                tag,
                body["sha"].as_str().unwrap(),
                "deploying",
            ))
        })
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/deploys/dnew0000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(deploy_on(
            "dnew0000",
            "prod",
            "v1.1.0",
            &new,
            "deploy_failed",
        )))
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/deploys/drb00000"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(deploy_on("drb00000", "prod", "v1.0.0", &old, "deployed")),
        )
        .mount(&keel)
        .await;
    let fast = [("KEEL_POLL_MS", "10")];

    // changes: what v1.1.0 brings over what prod runs.
    let out = w.keel(&w.repo, &["changes", "-s", "prod", "--json"]);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let changes = json_of(&out);
    assert_eq!(changes["to"]["tag"], "v1.1.0");
    assert_eq!(changes["commits"].as_array().unwrap().len(), 1);
    assert_eq!(changes["prs"], json!([7]));

    // promote needs -y without a terminal, then rolls back when Dokploy fails.
    let out = w.keel(
        &w.repo,
        &["promote", "--from", "stg", "--to", "prod", "--json"],
    );
    assert_eq!(out.status.code(), Some(32));
    let out = w.keel_env(
        &w.repo,
        &[
            "promote",
            "--from",
            "stg",
            "--to",
            "prod",
            "-y",
            "--rollback-on-failure",
            "--json",
        ],
        &fast,
    );
    assert_eq!(
        out.status.code(),
        Some(28),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let error = json_of(&out);
    assert_eq!(
        error["error"]["details"]["deploy"]["status"],
        "deploy_failed"
    );
    assert_eq!(error["error"]["details"]["rollback"]["status"], "deployed");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("rollback a v1.0.0")
    );
    let posts: Vec<Value> = keel
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/deploys" && r.method.as_str() == "POST")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(posts[0]["tag"], "v1.1.0");
    assert_eq!(posts[0]["scope"], "prod");
    assert_eq!(posts[0]["service"], "prod");
    assert_eq!(posts[1]["tag"], "v1.0.0");
    assert_eq!(posts[1]["sha"], old.as_str());

    // The same through deploy.
    let out = w.keel_env(
        &w.repo,
        &[
            "deploy",
            "-s",
            "prod",
            "-v",
            "v1.1.0",
            "--rollback-on-failure",
            "--json",
        ],
        &fast,
    );
    assert_eq!(
        out.status.code(),
        Some(28),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        json_of(&out)["error"]["details"]["rollback"]["tag"],
        "v1.0.0"
    );

    // The other way round is a plain promote: stg runs something else.
    let out = w.keel(
        &w.repo,
        &["promote", "--from", "prod", "--to", "stg", "-y", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A deploy as a v0.6.0 server writes it: `service`, no `scope`.
fn old_deploy(id: &str, tag: &str, sha: &str, status: &str) -> Value {
    let mut deploy = deploy_json(id, tag, sha, status);
    deploy.as_object_mut().unwrap().remove("scope");
    deploy
}

#[tokio::test]
async fn v0_6_servers_only_have_the_old_routes() {
    let keel = MockServer::start().await;
    let w = world(&keel.uri());
    let sha = commit_and_tag(&w, "a.txt", "feat: a", "v1.0.0");
    // Only the pre-v0.7.0 routes and names; /scopes is an unknown route (404, no keel error).
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/services"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "repo": "acme/app",
            "services": [{
                "alias": "stg", "kind": "compose", "tagVariable": null, "dokployId": "cmp1",
                "dokployName": "Shop/production/web",
                "current": old_deploy("d1", "v1.0.0", &sha, "deployed"), "last": null
            }]
        })))
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/deploys"))
        .and(body_partial_json(json!({"service": "stg"})))
        .respond_with(|req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            ResponseTemplate::new(201).set_body_json(old_deploy(
                "d00000000002",
                body["tag"].as_str().unwrap(),
                body["sha"].as_str().unwrap(),
                "waiting_ci",
            ))
        })
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/app/deploys"))
        .and(query_param("service", "stg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deploys": [
            old_deploy("d1", "v1.0.0", &sha, "deployed"),
        ]})))
        .mount(&keel)
        .await;
    Mock::given(method("PUT"))
        .and(path("/repos/acme/app/services/stg/lock"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "alias": "stg", "reason": "freeze", "lockedBy": "ana", "createdAt": "2026-11-09T10:00:00Z"
        })))
        .mount(&keel)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/repos/acme/app/services/stg/lock"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "wasLocked": true})),
        )
        .mount(&keel)
        .await;

    // scopes: the list, with `scope` added to each deploy for scripts.
    let out = w.keel(&w.repo, &["scopes", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let scopes = json_of(&out);
    assert_eq!(scopes[0]["alias"], "stg");
    assert_eq!(scopes[0]["current"]["scope"], "stg");
    assert_eq!(scopes[0]["current"]["service"], "stg");
    let table = w.keel(&w.repo, &["scopes"]);
    let table = String::from_utf8_lossy(&table.stdout);
    assert!(table.contains("stg") && table.contains("v1.0.0"), "{table}");

    // deploy, with the old --service flag too.
    let out = w.keel(&w.repo, &["deploy", "-s", "stg", "-v", "v1.0.0", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let deploy = json_of(&out);
    assert_eq!(deploy["deploy"]["scope"], "stg");
    assert_eq!(deploy["deploy"]["service"], "stg");
    let out = w.keel(
        &w.repo,
        &["deploy", "--service", "stg", "-v", "v1.0.0", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    // deploys -s filters with ?service= on old servers.
    let out = w.keel(&w.repo, &["deploys", "-s", "stg", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)[0]["scope"], "stg");

    // lock and unlock.
    let out = w.keel(&w.repo, &["lock", "-s", "stg", "-m", "freeze", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["lock"]["reason"], "freeze");
    let out = w.keel(&w.repo, &["unlock", "--scope", "stg", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["wasLocked"], true);

    // Each run tries /scopes once, then sticks to /services (lock and unlock
    // listed the scopes first, so they went straight to the old lock route).
    let requests = keel.received_requests().await.unwrap();
    let tried = |p: &str| requests.iter().filter(|r| r.url.path() == p).count();
    assert_eq!(tried("/repos/acme/app/scopes"), 6);
    assert_eq!(tried("/repos/acme/app/services"), 6);
    assert_eq!(tried("/repos/acme/app/scopes/stg/lock"), 0);
    assert_eq!(tried("/repos/acme/app/services/stg/lock"), 2);
    let posts: Vec<Value> = requests
        .iter()
        .filter(|r| r.url.path() == "/deploys")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(posts.len(), 2);
    assert!(
        posts
            .iter()
            .all(|p| p["scope"] == "stg" && p["service"] == "stg")
    );
}

/// A Dokploy with Shop/staging/web (cmp1) and Shop/production/web (cmp2).
async fn two_envs_dokploy(stg: &str, prod: &str) -> MockServer {
    let dokploy = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/project.all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "projectId": "p1", "name": "Shop",
            "environments": [
                {"environmentId": "e1", "name": "staging",
                 "compose": [{"composeId": "cmp1", "name": "web", "appName": "shop-web-a", "composeStatus": "done"}]},
                {"environmentId": "e2", "name": "production",
                 "compose": [{"composeId": "cmp2", "name": "web", "appName": "shop-web-b", "composeStatus": "done"}]}
            ]
        }])))
        .mount(&dokploy)
        .await;
    for (id, env) in [("cmp1", stg), ("cmp2", prod)] {
        Mock::given(method("GET"))
            .and(path("/api/compose.one"))
            .and(query_param("composeId", id))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "composeId": id, "name": "web", "appName": "x", "composeStatus": "done",
                "env": env, "composeFile": "services: {}\n", "sourceType": "raw"
            })))
            .mount(&dokploy)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/compose.saveEnvironment"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(true)))
        .mount(&dokploy)
        .await;
    dokploy
}

#[tokio::test]
async fn env_copy_moves_secrets_without_showing_them() {
    let rsa = r#""-----BEGIN PRIVATE KEY-----\nMIIEv-rsa-body\n-----END PRIVATE KEY-----""#;
    let stg = format!("STRIPE_KEY=sk_live_stg_9f8e\nJWT_PRIVATE_KEY={rsa}\nPORT=3000\n");
    let prod = "# production\nPORT=3000\nSTRIPE_KEY=sk_old_prod\n";
    let dokploy = two_envs_dokploy(&stg, prod).await;
    let keel = fake_keel().await;
    let w = world(&keel.uri());
    w.dokploy(&dokploy.uri());
    let secrets = ["sk_live_stg_9f8e", "MIIEv-rsa-body", "sk_old_prod"];
    let clean = |out: &Output| {
        let text = stdout_of(out);
        for secret in secrets {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    };

    // Compare only some keys: PORT matches, the secrets don't.
    let out = w.keel(
        &w.outside,
        &[
            "env",
            "diff",
            "staging/web",
            "production/web",
            "--key",
            "PORT",
            "--json",
        ],
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    clean(&out);
    assert_eq!(json_of(&out)["data"]["equal"], true);
    let out = w.keel(
        &w.outside,
        &[
            "env",
            "diff",
            "staging/web",
            "production/web",
            "--key",
            "STRIPE_KEY",
            "--key",
            "JWT_PRIVATE_KEY",
            "--json",
        ],
    );
    clean(&out);
    let diff = &json_of(&out)["data"]["diff"];
    assert_eq!(diff["equal"], false);
    assert_eq!(diff["different_value"], json!(["STRIPE_KEY"]));
    assert_eq!(diff["only_in_a"], json!(["JWT_PRIVATE_KEY"]));

    // A different value in the destination needs --overwrite.
    let copy = |extra: &[&str]| {
        let mut args = vec![
            "plan",
            "env-copy",
            "--from",
            "staging/web",
            "--to",
            "production/web",
            "--key",
            "STRIPE_KEY",
            "--key",
            "JWT_PRIVATE_KEY:JWT_KEY",
        ];
        args.extend_from_slice(extra);
        args.push("--json");
        w.keel(&w.outside, &args)
    };
    let out = copy(&[]);
    assert_eq!(out.status.code(), Some(20), "{}", stdout_of(&out));
    clean(&out);
    assert!(
        json_of(&out)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--overwrite")
    );

    let out = copy(&["--overwrite"]);
    assert!(out.status.success(), "{}", stdout_of(&out));
    clean(&out);
    let plan = json_of(&out);
    assert_eq!(plan["operation"], "compose.saveEnvironment");
    let changes = &plan["changes"]["key_changes"];
    assert_eq!(changes["changed"][0]["key"], "STRIPE_KEY");
    assert_eq!(changes["added"][0]["key"], "JWT_KEY");
    assert_eq!(changes["copied_from"]["service"], "Shop/staging/web");
    assert_eq!(
        changes["copied_from"]["keys"],
        json!(["STRIPE_KEY", "JWT_PRIVATE_KEY → JWT_KEY"])
    );
    assert_eq!(plan["changes"]["origin"], "env-copy");

    let id = plan["plan_id"].as_str().unwrap().to_owned();
    let token = plan["approval_token_sha256"].as_str().unwrap().to_owned();
    let applied = w.keel(
        &w.outside,
        &["apply", "--plan", &id, "--approve", &token, "--json"],
    );
    assert!(applied.status.success(), "{}", stdout_of(&applied));
    clean(&applied);
    let requests = dokploy.received_requests().await.unwrap();
    let saved = requests
        .iter()
        .find(|r| r.url.path() == "/api/compose.saveEnvironment")
        .unwrap();
    let saved: Value = serde_json::from_slice(&saved.body).unwrap();
    assert_eq!(saved["composeId"], "cmp2");
    // Byte for byte, comments and order kept.
    assert_eq!(
        saved["env"],
        format!("# production\nPORT=3000\nSTRIPE_KEY=sk_live_stg_9f8e\nJWT_KEY={rsa}\n")
    );
}

#[tokio::test]
async fn env_diff_compares_names_only() {
    let dokploy = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/project.all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "projectId": "p1", "name": "Shop",
            "environments": [
                {"environmentId": "e1", "name": "staging",
                 "compose": [{"composeId": "cmp1", "name": "web", "appName": "shop-web-a", "composeStatus": "done"}]},
                {"environmentId": "e2", "name": "production",
                 "compose": [{"composeId": "cmp2", "name": "web", "appName": "shop-web-b", "composeStatus": "done"}]}
            ]
        }])))
        .mount(&dokploy)
        .await;
    for (id, env) in [
        ("cmp1", "A=only-a\nSHARED=same\nTOKEN=stg-secret\n"),
        ("cmp2", "SHARED=same\nTOKEN=prod-secret\nB=only-b\n"),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/compose.one"))
            .and(query_param("composeId", id))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "composeId": id, "name": "web", "appName": "x", "composeStatus": "done",
                "env": env, "composeFile": "services: {}\n", "sourceType": "raw"
            })))
            .mount(&dokploy)
            .await;
    }
    let keel = fake_keel().await;
    let w = world(&keel.uri());
    w.dokploy(&dokploy.uri());
    let out = w.keel(
        &w.outside,
        &["env", "diff", "staging/web", "production/web", "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    for secret in ["only-a", "only-b", "stg-secret", "prod-secret", "=same"] {
        assert!(!text.contains(secret), "{text}");
    }
    let diff = &json_of(&out)["data"]["diff"];
    assert_eq!(diff["only_in_a"], json!(["A"]));
    assert_eq!(diff["only_in_b"], json!(["B"]));
    assert_eq!(diff["different_value"], json!(["TOKEN"]));
    assert_eq!(diff["same_value"], json!(["SHARED"]));
}

#[tokio::test]
async fn init_and_skills() {
    let keel = fake_keel().await;
    let w = world(&keel.uri());
    let no_gh = [("KEEL_GH", "keel-test-no-gh")];

    // init --check reports what is missing; init writes the workflow.
    let out = w.keel_env(&w.repo, &["init", "--check", "--json"], &no_gh);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let report = json_of(&out);
    assert_eq!(report["error"]["details"]["workflow"]["status"], "missing");
    assert_eq!(report["error"]["details"]["keel"]["linked"], true);
    let out = w.keel_env(&w.repo, &["init", "--json"], &no_gh);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(json_of(&out)["workflow"]["status"], "created");
    assert!(w.repo.join(".github/workflows/keel-release.yml").exists());
    let out = w.keel_env(&w.repo, &["init", "--check", "--json"], &no_gh);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    std::fs::write(
        w.repo.join(".github/workflows/keel-release.yml"),
        "name: mine\n",
    )
    .unwrap();
    let out = w.keel_env(&w.repo, &["init", "--json"], &no_gh);
    assert_eq!(out.status.code(), Some(20));
    let out = w.keel_env(&w.repo, &["init", "--force", "--json"], &no_gh);
    assert!(out.status.success());

    // skills from this checkout, for Claude and Codex/Copilot.
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = source.to_str().unwrap();
    let out = w.keel(
        &w.repo,
        &["skills", "add", "keel-cli", "--from", source, "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    for dir in [".claude/skills/keel-cli", ".agents/skills/keel-cli"] {
        assert!(w.repo.join(dir).join("SKILL.md").exists(), "{dir}");
        assert!(w.repo.join(dir).join(".keel-skill.json").exists(), "{dir}");
    }
    let list = json_of(&w.keel(&w.repo, &["skills", "--from", source, "--json"]));
    assert!(
        list["available"]
            .as_array()
            .unwrap()
            .contains(&json!("keel-cli"))
    );
    assert_eq!(list["installed"].as_array().unwrap().len(), 2);
    // A skill somebody wrote by hand is never touched.
    std::fs::create_dir_all(w.repo.join(".claude/skills/keel-docs")).unwrap();
    let out = w.keel(
        &w.repo,
        &[
            "skills",
            "add",
            "keel-docs",
            "--agent",
            "claude",
            "--from",
            source,
            "--json",
        ],
    );
    assert_eq!(out.status.code(), Some(20));
    let out = w.keel(&w.repo, &["skills", "remove", "keel-cli", "--json"]);
    assert!(out.status.success());
    assert!(!w.repo.join(".claude/skills/keel-cli").exists());
}

// ------------------------------------------------------------------ keel init

/// What the fake keel knows about acme/app.
#[derive(Default)]
struct LinkState {
    linked: bool,
    scopes: Vec<Value>,
    tokens: u32,
}

/// A keel v0.8.0 with the routes that link repos, holding its state in memory.
/// `create_status` overrides what `POST /apps` answers (e.g. 403).
async fn fake_linking_keel(linked: bool, create_status: Option<u16>) -> MockServer {
    use std::sync::{Arc, Mutex};
    let keel = MockServer::start().await;
    let state = Arc::new(Mutex::new(LinkState {
        linked,
        ..Default::default()
    }));
    let app = json!({"id": "app_1", "name": "app", "repo": "acme/app", "createdAt": "2026-11-10T10:00:00Z"});
    let s = state.clone();
    let a = app.clone();
    Mock::given(method("GET"))
        .and(path("/repos/acme/app"))
        .respond_with(move |_: &Request| {
            let s = s.lock().unwrap();
            if s.linked {
                ResponseTemplate::new(200).set_body_json(json!({"app": a, "scopes": s.scopes}))
            } else {
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "acme/app no está vinculado"}))
            }
        })
        .mount(&keel)
        .await;
    let s = state.clone();
    Mock::given(method("POST"))
        .and(path("/apps"))
        .respond_with(move |_: &Request| {
            if let Some(status) = create_status {
                return ResponseTemplate::new(status)
                    .set_body_json(json!({"error": "Tu rol (maintainer) no permite crear apps."}));
            }
            let mut s = s.lock().unwrap();
            if s.linked {
                return ResponseTemplate::new(409).set_body_json(json!({"error": "ya existe"}));
            }
            s.linked = true;
            s.tokens += 1;
            ResponseTemplate::new(201)
                .set_body_json(json!({"app": app, "ciToken": format!("keel_ci_tok{}", s.tokens)}))
        })
        .mount(&keel)
        .await;
    let s = state.clone();
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/ci-token"))
        .respond_with(move |_: &Request| {
            let mut s = s.lock().unwrap();
            s.tokens += 1;
            ResponseTemplate::new(200)
                .set_body_json(json!({"ciToken": format!("keel_ci_tok{}", s.tokens)}))
        })
        .mount(&keel)
        .await;
    let s = state.clone();
    Mock::given(method("POST"))
        .and(path("/repos/acme/app/scopes"))
        .respond_with(move |req: &Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let mut s = s.lock().unwrap();
            if s.scopes.iter().any(|x| x["alias"] == body["alias"]) {
                return ResponseTemplate::new(409).set_body_json(json!({"error": "ya existe"}));
            }
            let item = json!({
                "alias": body["alias"], "kind": body["kind"], "dokployId": body["dokployId"],
                "tagVariable": body["tagVariable"], "current": null, "last": null
            });
            s.scopes.push(item.clone());
            ResponseTemplate::new(201).set_body_json(item)
        })
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/dokploy/services"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"services": [
            {"kind": "compose", "id": "cmp1", "name": "web", "appName": "shop-web", "project": "Shop",
             "environment": "production", "dashboardUrl": "https://dokploy.acme.dev/compose/cmp1", "linked": null},
            {"kind": "application", "id": "app1", "name": "api", "project": "Shop",
             "environment": "staging", "dashboardUrl": "https://dokploy.acme.dev/application/app1", "linked": null},
        ]})))
        .mount(&keel)
        .await;
    keel
}

async fn requests_to(keel: &MockServer, verb: &str, route: &str) -> Vec<Request> {
    keel.received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == verb && r.url.path() == route)
        .collect()
}

/// A fake `gh` (a shell script) that records its args in args.log, the stdin
/// of `secret set` in stdin.log, and keeps the secret and variable as files.
#[cfg(unix)]
struct FakeGh {
    dir: PathBuf,
    script: PathBuf,
}

#[cfg(unix)]
impl FakeGh {
    fn new(w: &World) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = w.home.parent().unwrap().join("fake-gh");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("gh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
dir="$KEEL_FAKE_GH_DIR"
printf '%s\n' "$*" >> "$dir/args.log"
case "$1" in
  --version) echo "gh version 2.0.0 (fake)"; exit 0 ;;
  auth) exit 0 ;;
  secret)
    case "$2" in
      set) cat >> "$dir/stdin.log"; echo >> "$dir/stdin.log"
           grep -qx "$3" "$dir/secret" 2>/dev/null || printf '%s\n' "$3" >> "$dir/secret"; exit 0 ;;
      list) [ -f "$dir/secret" ] && sed 's/$/\t2026-11-10T00:00:00Z/' "$dir/secret"; exit 0 ;;
    esac ;;
  variable)
    case "$2" in
      get) [ -f "$dir/variable" ] && { cat "$dir/variable"; exit 0; }
           echo "variable KEEL_API_URL was not found" >&2; exit 1 ;;
      set) shift 2
           while [ $# -gt 0 ]; do
             [ "$1" = "--body" ] && printf '%s\n' "$2" > "$dir/variable"
             shift
           done
           exit 0 ;;
    esac ;;
  pr) echo "https://github.com/acme/app/pull/7"; exit 0 ;;
esac
echo "unexpected: $*" >&2
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir, script }
    }

    fn env(&self) -> [(&str, &str); 2] {
        [
            ("KEEL_GH", self.script.to_str().unwrap()),
            ("KEEL_FAKE_GH_DIR", self.dir.to_str().unwrap()),
        ]
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.join(file)).unwrap_or_default()
    }
}

fn stdout_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[cfg(unix)]
#[tokio::test]
async fn init_links_a_fresh_repo_and_is_idempotent() {
    let keel = fake_linking_keel(false, None).await;
    let w = world(&keel.uri());
    let gh = FakeGh::new(&w);

    let out = w.keel_env(
        &w.repo,
        &[
            "init",
            "-y",
            "--scope",
            "prod=cmp1",
            "--tag-variable",
            "prod=IMAGE_TAG",
            "--scope",
            "stg=https://dokploy.acme.dev/application/app1",
            "--json",
        ],
        &gh.env(),
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    assert!(!stdout_of(&out).contains("keel_ci_tok"), "the token leaked");
    let report = json_of(&out);
    assert_eq!(report["app"]["status"], "created");
    assert_eq!(report["github"]["secret"], "set");
    assert_eq!(report["github"]["variable"], "set");
    assert_eq!(report["workflow"]["status"], "created");
    assert_eq!(report["scopes"]["aliases"], json!(["prod", "stg"]));
    assert_eq!(report["audit"]["ok"], true, "{report}");
    assert_eq!(report["audit"]["keel"]["scopes_count"], 2);
    // 127.0.0.1 can't be reached from GitHub's runners.
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("ci-result"))
    );
    assert!(w.repo.join(".github/workflows/keel-release.yml").exists());
    // The token went to gh's stdin and nowhere in its argv.
    assert_eq!(gh.read("stdin.log"), "keel_ci_tok1\n");
    let args = gh.read("args.log");
    assert!(!args.contains("keel_ci_tok"), "{args}");
    assert!(args.contains("secret set DEPLOY_API_TOKEN --repo acme/app"));
    assert_eq!(gh.read("variable").trim(), keel.uri());
    let scopes = requests_to(&keel, "POST", "/repos/acme/app/scopes").await;
    let bodies: Vec<Value> = scopes
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        bodies[0],
        json!({"alias": "prod", "kind": "compose", "dokployId": "cmp1", "tagVariable": "IMAGE_TAG"})
    );
    assert_eq!(
        bodies[1],
        json!({"alias": "stg", "kind": "application", "dokployId": "app1"})
    );

    // Again: everything is already there.
    let out = w.keel_env(
        &w.repo,
        &["init", "--scope", "prod=cmp1", "--json"],
        &gh.env(),
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    let report = json_of(&out);
    assert_eq!(report["app"]["status"], "linked");
    assert_eq!(report["github"]["secret"], "present");
    assert_eq!(report["github"]["variable"], "present");
    assert_eq!(report["workflow"]["status"], "up_to_date");
    let statuses: Vec<&str> = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| !["repo", "gh"].contains(&s["step"].as_str().unwrap()))
        .map(|s| s["status"].as_str().unwrap())
        .collect();
    assert!(statuses.iter().all(|s| *s != "done"), "{report}");
    assert_eq!(requests_to(&keel, "POST", "/apps").await.len(), 1);
    assert_eq!(
        requests_to(&keel, "POST", "/repos/acme/app/scopes")
            .await
            .len(),
        2
    );
    assert_eq!(gh.read("args.log").matches("secret set").count(), 1);

    // The check passes too, and tells the scopes and the warning.
    let out = w.keel_env(&w.repo, &["init", "--check", "--json"], &gh.env());
    assert!(out.status.success(), "{}", stdout_of(&out));
    let check = json_of(&out);
    assert_eq!(check["keel"]["scopes_count"], 2);
    assert_eq!(check["warnings"].as_array().unwrap().len(), 1);

    // Rotating needs -y without a terminal, and replaces the secret.
    let out = w.keel_env(&w.repo, &["init", "--rotate-token", "--json"], &gh.env());
    assert_eq!(out.status.code(), Some(32), "{}", stdout_of(&out));
    assert!(
        requests_to(&keel, "POST", "/repos/acme/app/ci-token")
            .await
            .is_empty()
    );
    let out = w.keel_env(
        &w.repo,
        &["init", "--rotate-token", "-y", "--json"],
        &gh.env(),
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    assert!(!stdout_of(&out).contains("keel_ci_tok"));
    let report = json_of(&out);
    assert_eq!(report["app"]["status"], "rotated");
    assert_eq!(report["github"]["secret"], "set");
    assert_eq!(gh.read("stdin.log"), "keel_ci_tok1\nkeel_ci_tok2\n");
    assert!(!gh.read("args.log").contains("keel_ci_tok"));

    // People see one line per step.
    let out = w.keel_env(&w.repo, &["init"], &gh.env());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("• acme/app ya está vinculado en keel (2 scope(s))"),
        "{text}"
    );
    assert!(
        text.contains("• secret DEPLOY_API_TOKEN ya existe"),
        "{text}"
    );
    assert!(text.contains("Revisión (keel init --check)"), "{text}");
}

#[tokio::test]
async fn init_without_gh_creates_nothing() {
    let keel = fake_linking_keel(false, None).await;
    let w = world(&keel.uri());
    let no_gh = [("KEEL_GH", "keel-test-no-gh")];

    let out = w.keel_env(&w.repo, &["init", "-y", "--json"], &no_gh);
    assert_eq!(out.status.code(), Some(20), "{}", stdout_of(&out));
    let error = json_of(&out);
    assert_eq!(error["error"]["kind"], "refused");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gh auth login")
    );
    // --no-github without --show-token at a terminal refuses too.
    let out = w.keel_env(&w.repo, &["init", "-y", "--no-github", "--json"], &no_gh);
    assert_eq!(out.status.code(), Some(20), "{}", stdout_of(&out));
    let out = w.keel_env(
        &w.repo,
        &["init", "-y", "--no-github", "--show-token", "--json"],
        &no_gh,
    );
    assert_eq!(out.status.code(), Some(20), "{}", stdout_of(&out));
    assert!(requests_to(&keel, "POST", "/apps").await.is_empty());
    assert!(!w.repo.join(".github/workflows/keel-release.yml").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn init_needs_admin_to_create_the_app() {
    let keel = fake_linking_keel(false, Some(403)).await;
    let w = world(&keel.uri());
    let gh = FakeGh::new(&w);
    let out = w.keel_env(&w.repo, &["init", "-y", "--json"], &gh.env());
    assert_eq!(out.status.code(), Some(33), "{}", stdout_of(&out));
    let error = json_of(&out);
    assert_eq!(error["error"]["kind"], "forbidden");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("Tu rol (maintainer)"), "{message}");
    assert!(
        message.contains("crear apps requiere rol admin"),
        "{message}"
    );
    assert!(!gh.read("args.log").contains("secret set"));
}

#[tokio::test]
async fn init_on_servers_that_cannot_link() {
    let no_gh = [("KEEL_GH", "keel-test-no-gh")];
    // A v0.7.0 server without the app: it can't be created from the CLI.
    let keel = MockServer::start().await;
    let w = world(&keel.uri());
    let out = w.keel_env(&w.repo, &["init", "-y", "--json"], &no_gh);
    assert_eq!(out.status.code(), Some(26), "{}", stdout_of(&out));
    let error = json_of(&out);
    assert_eq!(error["error"]["kind"], "keel_unreachable");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("actualízalo a v0.8.0 o usa el admin")
    );
    // With the app linked, it still checks; rotating or adding scopes is refused.
    let keel = fake_keel().await;
    let w = world(&keel.uri());
    for args in [
        &["init", "--rotate-token", "-y", "--json"][..],
        &["init", "--scope", "prod=cmp1", "--json"][..],
    ] {
        let out = w.keel_env(&w.repo, args, &no_gh);
        assert_eq!(out.status.code(), Some(26), "{}", stdout_of(&out));
    }
    let out = w.keel_env(&w.repo, &["init", "--json"], &no_gh);
    assert!(out.status.success(), "{}", stdout_of(&out));
    assert_eq!(json_of(&out)["app"]["old_server"], true);
    assert!(
        requests_to(&keel, "POST", "/repos/acme/app/ci-token")
            .await
            .is_empty()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn init_opens_a_pr_with_the_workflow() {
    let keel = fake_linking_keel(true, None).await;
    let w = world(&keel.uri());
    let gh = FakeGh::new(&w);
    std::fs::write(gh.dir.join("secret"), "").unwrap();

    let out = w.keel_env(&w.repo, &["init", "--pr", "--json"], &gh.env());
    assert!(out.status.success(), "{}", stdout_of(&out));
    let report = json_of(&out);
    assert_eq!(report["pr"]["status"], "opened", "{report}");
    assert_eq!(report["pr"]["url"], "https://github.com/acme/app/pull/7");
    let args = gh.read("args.log");
    assert!(
        args.contains("pr create --repo acme/app --base main --head keel/init"),
        "{args}"
    );

    let remote = Command::new("git")
        .args(["ls-remote", "--heads", "origin"])
        .current_dir(&w.repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    let heads = String::from_utf8_lossy(&remote.stdout);
    assert!(heads.contains("refs/heads/keel/init"), "{heads}");
    // Only the workflow, on its own branch; main and the checkout are untouched.
    git(
        &w.repo,
        &[
            "fetch",
            "--quiet",
            "origin",
            "keel/init:refs/remotes/origin/keel/init",
        ],
    );
    let changed = Command::new("git")
        .args([
            "diff",
            "--name-only",
            "main",
            "refs/remotes/origin/keel/init",
        ])
        .current_dir(&w.repo)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&changed.stdout).trim(),
        ".github/workflows/keel-release.yml"
    );
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(&w.repo)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "main");

    // Again: the branch is already there, so no second PR.
    let out = w.keel_env(&w.repo, &["init", "--pr", "--json"], &gh.env());
    assert!(out.status.success(), "{}", stdout_of(&out));
    assert_eq!(json_of(&out)["pr"]["status"], "branch_exists");
    assert_eq!(gh.read("args.log").matches("pr create").count(), 1);
}

/// A release workflow written by hand, like the ones in payments-api or helm.
#[cfg(unix)]
const MAIN_WORKFLOW: &str = "name: main
on:
  push:
    tags: ['v*.*.*']
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: make test
  notify-keel:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - env:
          KEEL_API_URL: ${{ vars.KEEL_API_URL }}
          TOKEN: ${{ secrets.KEEL_CI_TOKEN }}
        run: curl -X POST \"$KEEL_API_URL/ci-result\" -H \"Authorization: Bearer $TOKEN\"
";

#[cfg(unix)]
#[tokio::test]
async fn init_keeps_the_repos_own_workflow_and_api_url() {
    let keel = fake_linking_keel(false, None).await;
    let w = world(&keel.uri());
    let gh = FakeGh::new(&w);
    let gateway = "https://gateway.acme.dev/keel/api";
    std::fs::create_dir_all(w.repo.join(".github/workflows")).unwrap();
    std::fs::write(w.repo.join(".github/workflows/main.yml"), MAIN_WORKFLOW).unwrap();
    // The repo already reports to a public gateway, not to keel's internal URL.
    std::fs::write(gh.dir.join("variable"), format!("{gateway}\n")).unwrap();

    let out = w.keel_env(
        &w.repo,
        &["init", "-y", "--secret", "KEEL_CI_TOKEN", "--json"],
        &gh.env(),
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    assert!(!stdout_of(&out).contains("keel_ci_tok"), "the token leaked");
    let report = json_of(&out);
    assert_eq!(report["app"]["status"], "created");
    assert_eq!(report["github"]["secret"], "set");
    assert_eq!(report["github"]["secret_name"], "KEEL_CI_TOKEN");
    assert_eq!(report["github"]["variable"], "present");
    assert_eq!(report["github"]["variable_value"], gateway);
    assert_eq!(report["workflow"]["status"], "external");
    assert_eq!(
        report["workflow"]["external"],
        json!([".github/workflows/main.yml"])
    );
    assert_eq!(report["audit"]["workflow"]["status"], "external");
    assert_eq!(report["audit"]["github"]["secret"], true, "{report}");
    assert!(!w.repo.join(".github/workflows/keel-release.yml").exists());
    assert_eq!(gh.read("variable").trim(), gateway);
    assert_eq!(gh.read("stdin.log"), "keel_ci_tok1\n");
    let args = gh.read("args.log");
    assert!(
        args.contains("secret set KEEL_CI_TOKEN --repo acme/app"),
        "{args}"
    );
    assert!(!args.contains("keel_ci_tok"), "{args}");
    assert!(!args.contains("variable set"), "{args}");

    // --check agrees, with the same secret name.
    let out = w.keel_env(
        &w.repo,
        &["init", "--check", "--secret", "KEEL_CI_TOKEN", "--json"],
        &gh.env(),
    );
    // Only the scopes are missing (none were given).
    assert_eq!(out.status.code(), Some(2), "{}", stdout_of(&out));
    let check = json_of(&out)["error"]["details"].clone();
    assert_eq!(check["workflow"]["status"], "external", "{check}");
    assert_eq!(check["github"]["secret"], true);
    let problems = check["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{check}");
    assert!(problems[0].as_str().unwrap().contains("scopes"));

    // --ci-api-url replaces the value; --workflow writes keel's template anyway.
    let out = w.keel_env(
        &w.repo,
        &[
            "init",
            "--secret",
            "KEEL_CI_TOKEN",
            "--ci-api-url",
            "gw2.acme.dev/keel/api",
            "--workflow",
            "--json",
        ],
        &gh.env(),
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    let report = json_of(&out);
    assert_eq!(report["github"]["variable"], "set");
    assert_eq!(gh.read("variable").trim(), "https://gw2.acme.dev/keel/api");
    assert_eq!(report["workflow"]["status"], "created");
    let written =
        std::fs::read_to_string(w.repo.join(".github/workflows/keel-release.yml")).unwrap();
    assert!(written.contains("${{ secrets.KEEL_CI_TOKEN }}"));
    // No second app and no second token.
    assert_eq!(requests_to(&keel, "POST", "/apps").await.len(), 1);
    assert_eq!(gh.read("args.log").matches("secret set").count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn init_sets_the_orgs_ci_api_url() {
    let keel = fake_linking_keel(false, None).await;
    let w = world(&keel.uri());
    let gh = FakeGh::new(&w);
    let gateway = "https://gateway.acme.dev/keel/api";
    let out = w.keel_env(
        &w.repo,
        &[
            "--org",
            "github.com:acme",
            "login",
            "--api-url",
            &keel.uri(),
            "--token",
            "",
            "--ci-api-url",
            "gateway.acme.dev/keel/api",
            "--json",
        ],
        &gh.env(),
    );
    assert!(out.status.success(), "{}", stdout_of(&out));
    assert_eq!(json_of(&out)["ciApiUrl"], gateway);

    let out = w.keel_env(&w.repo, &["init", "-y", "--json"], &gh.env());
    assert!(out.status.success(), "{}", stdout_of(&out));
    let report = json_of(&out);
    assert_eq!(report["github"]["variable"], "set");
    assert_eq!(gh.read("variable").trim(), gateway);
    assert_eq!(report["workflow"]["status"], "created");
    // An unrelated value set by hand later is kept, with a warning that names the org's URL.
    std::fs::write(gh.dir.join("variable"), "https://elsewhere.dev/api\n").unwrap();
    let out = w.keel_env(&w.repo, &["init", "--json"], &gh.env());
    let report = json_of(&out);
    assert_eq!(report["github"]["variable"], "present");
    assert_eq!(gh.read("variable").trim(), "https://elsewhere.dev/api");
    assert!(
        report["warnings"].as_array().unwrap().iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("--ci-api-url https://gateway.acme.dev/keel/api")),
        "{report}"
    );
}

fn database_json() -> Value {
    json!({
        "id": "db1", "name": "shop/production/pg", "dokployUrl": "https://dokploy.example.com/…/postgres/pg1",
        "dokployId": "pg1", "host": "shop-pg-x1", "port": 5432, "databaseName": "shop",
        "connectHost": null, "connectPort": null,
        "admin": {"user": "postgres", "source": "dokploy", "checkedAt": "2026-11-01T10:00:00Z"},
        "createdAt": "2026-11-01T10:00:00Z", "roleCount": 1
    })
}

fn mongo_json() -> Value {
    json!({
        "id": "db2", "name": "eventos", "engine": "mongo", "dokployUrl": "https://dokploy.example.com/…/mongo/mg1",
        "dokployId": "mg1", "host": "shop-mongo-x2", "port": 27017, "databaseName": "admin",
        "connectHost": null, "connectPort": null, "admin": null, "createdAt": "2026-11-01T10:00:00Z", "roleCount": 0
    })
}

fn role_json() -> Value {
    json!({
        "id": "r1", "roleName": "hooks", "grants": [{"database": "shop", "schema": "public", "level": "read"}],
        "env": {"repo": "acme/app", "scope": "stg", "variable": "POSTGRES_DSN"},
        "createdBy": "ana", "createdAt": "2026-11-01T10:00:00Z", "rotatedAt": null
    })
}

async fn fake_database_keel() -> MockServer {
    let keel = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/databases"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"enabled": true, "databases": [database_json(), mongo_json()]}),
            ),
        )
        .mount(&keel)
        .await;
    Mock::given(method("GET"))
        .and(path("/databases/db1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"enabled": true, "database": database_json(), "roles": [role_json()]}),
        ))
        .mount(&keel)
        .await;
    Mock::given(method("PUT"))
        .and(path("/databases/db1/admin"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"user": "keel_admin", "superuser": false, "serverVersion": "17.2"}),
        ))
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/databases/db1/roles"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "role": role_json(), "written": "acme/app · stg → POSTGRES_DSN (nueva)", "warnings": []
        })))
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/databases/db2/roles"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "role": {"id": "r2", "roleName": "hooks", "grants": [{"database": "eventos", "schema": "", "level": "readwrite"}],
                     "env": null, "createdBy": "ana", "createdAt": "2026-11-01T10:00:00Z", "rotatedAt": null},
            "warnings": [], "password": "M0ngoPasswordFromKeel00000000000",
            "dsn": "mongodb://hooks:M0ngoPasswordFromKeel00000000000@shop-mongo-x2:27017/eventos?authSource=admin"
        })))
        .mount(&keel)
        .await;
    Mock::given(method("POST"))
        .and(path("/databases/db1/roles/hooks/rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "role": role_json(), "warnings": [],
            "password": "S3cretGeneratedByKeel000000000000",
            "dsn": "postgres://hooks:S3cretGeneratedByKeel000000000000@shop-pg-x1:5432/shop",
            "envError": "No se pudo escribir POSTGRES_DSN en acme/app · stg: Dokploy caído"
        })))
        .mount(&keel)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/databases/db1/roles/hooks"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({"error": "Tu rol (maintainer) no permite revocar credenciales de bases de datos en keel."})),
        )
        .mount(&keel)
        .await;
    keel
}

#[tokio::test]
async fn db_apply_creates_the_roles_of_a_catalog() {
    let keel = fake_database_keel().await;
    let w = world(&keel.uri());
    let catalog = w.outside.join("roles.json");
    std::fs::write(
        &catalog,
        json!({"roles": [
            {"role": "hooks", "service": "hooks", "schemas": ["public"]},
            {"role": "ai_api", "service": "ai-api", "owns": ["ai"]},
            {"role": "payments_api", "service": "payments", "env": "DATABASE_URL",
             "schemas": ["payments"], "reads": {"public": ["organizations"]}}
        ]})
        .to_string(),
    )
    .unwrap();
    let file = catalog.to_str().unwrap();
    let base = [
        "db",
        "apply",
        "db1",
        file,
        "-s",
        "dev",
        "--owner",
        "acme",
        "--map",
        "payments=acme/payments-api",
    ];

    // The plan alone changes nothing; hooks is already managed and is skipped.
    let dry = w.keel(&w.outside, &[&base[..], &["--dry-run", "--json"]].concat());
    assert!(dry.status.success(), "{}", stdout_of(&dry));
    let plan = json_of(&dry);
    assert_eq!(plan["skipped"], json!(["hooks"]));
    assert_eq!(plan["plan"][1]["repo"], "acme/payments-api");
    assert!(
        requests_to(&keel, "POST", "/databases/db1/roles")
            .await
            .is_empty()
    );

    // Without a terminal it needs -y.
    let unconfirmed = w.keel(&w.outside, &base);
    assert_eq!(
        unconfirmed.status.code(),
        Some(32),
        "{}",
        stdout_of(&unconfirmed)
    );

    let applied = w.keel(&w.outside, &[&base[..], &["-y"]].concat());
    assert!(applied.status.success(), "{}", stdout_of(&applied));
    let sent: Vec<Value> = requests_to(&keel, "POST", "/databases/db1/roles")
        .await
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(
        sent,
        vec![
            json!({"roleName": "ai_api", "adopt": true, "repo": "acme/ai-api", "scope": "dev", "envVariable": "POSTGRES_DSN",
                   "grants": [{"schema": "ai", "level": "owner", "existing": true, "createSchemas": true}]}),
            json!({"roleName": "payments_api", "adopt": true, "repo": "acme/payments-api", "scope": "dev", "envVariable": "DATABASE_URL",
                   "grants": [{"schema": "payments", "level": "write"},
                              {"schema": "public", "level": "read", "tables": ["organizations"]}]}),
        ]
    );
}

#[tokio::test]
async fn db_manages_database_credentials_through_keel() {
    let keel = fake_database_keel().await;
    let w = world(&keel.uri());

    let list = w.keel(&w.outside, &["db", "list", "--json"]);
    assert!(list.status.success(), "{}", stdout_of(&list));
    assert_eq!(json_of(&list)["databases"][0]["name"], "shop/production/pg");

    // By name (with slashes): the CLI sends the id.
    let show = w.keel(&w.outside, &["db", "show", "shop/production/pg"]);
    assert!(show.status.success(), "{}", stdout_of(&show));
    let text = stdout_of(&show);
    assert!(
        text.contains("hooks")
            && text.contains("shop.public:read")
            && text.contains("POSTGRES_DSN"),
        "{text}"
    );

    let list = stdout_of(&w.keel(&w.outside, &["db", "list"]));
    assert!(
        list.contains("MongoDB") && list.contains("Postgres"),
        "{list}"
    );

    // MongoDB: an access is base:nivel, sent as the schema for keel to read as the database.
    let mongo = w.keel(
        &w.outside,
        &[
            "db",
            "create",
            "eventos",
            "hooks",
            "-a",
            "eventos:readwrite",
        ],
    );
    assert!(mongo.status.success(), "{}", stdout_of(&mongo));
    assert!(
        stdout_of(&mongo).contains("mongodb://hooks:"),
        "{}",
        stdout_of(&mongo)
    );
    let sent: Value =
        serde_json::from_slice(&requests_to(&keel, "POST", "/databases/db2/roles").await[0].body)
            .unwrap();
    assert_eq!(
        sent["grants"],
        json!([{"schema": "eventos", "level": "readwrite"}])
    );

    let missing = w.keel(&w.outside, &["db", "show", "nope", "--json"]);
    assert_eq!(missing.status.code(), Some(4));

    // The admin password comes from stdin, never from argv.
    let admin = w.keel_input(
        &w.outside,
        &[
            "db",
            "admin",
            "db1",
            "--user",
            "keel_admin",
            "--password-stdin",
            "--json",
        ],
        "hunter2-admin\n",
    );
    assert!(admin.status.success(), "{}", stdout_of(&admin));
    let sent: Value =
        serde_json::from_slice(&requests_to(&keel, "PUT", "/databases/db1/admin").await[0].body)
            .unwrap();
    assert_eq!(
        sent,
        json!({"source": "manual", "user": "keel_admin", "password": "hunter2-admin"})
    );
    let no_password = w.keel(&w.outside, &["db", "admin", "db1", "--user", "keel_admin"]);
    assert_eq!(
        no_password.status.code(),
        Some(32),
        "{}",
        stdout_of(&no_password)
    );

    // The scope's repo is this folder's.
    let create = w.keel(
        &w.repo,
        &[
            "db",
            "create",
            "shop/production/pg",
            "hooks",
            "-a",
            "public:read",
            "-a",
            "shop.hooks:owner",
            "-s",
            "stg",
            "--json",
        ],
    );
    assert!(create.status.success(), "{}", stdout_of(&create));
    assert!(json_of(&create)["password"].is_null());
    let sent: Value =
        serde_json::from_slice(&requests_to(&keel, "POST", "/databases/db1/roles").await[0].body)
            .unwrap();
    assert_eq!(
        sent,
        json!({
            "roleName": "hooks",
            "grants": [{"schema": "public", "level": "read"}, {"database": "shop", "schema": "hooks", "level": "owner"}],
            "repo": "acme/app", "scope": "stg"
        })
    );
    let bad = w.keel(
        &w.outside,
        &["db", "create", "db1", "x", "-a", "public:admin"],
    );
    assert_eq!(bad.status.code(), Some(2), "{}", stdout_of(&bad));

    // Without a terminal, rotating needs -y; the password is shown once.
    let unconfirmed = w.keel(&w.outside, &["db", "rotate", "db1", "hooks"]);
    assert_eq!(unconfirmed.status.code(), Some(32));
    assert!(
        requests_to(&keel, "POST", "/databases/db1/roles/hooks/rotate")
            .await
            .is_empty()
    );
    let rotate = w.keel(&w.outside, &["db", "rotate", "db1", "hooks", "-y"]);
    assert!(rotate.status.success(), "{}", stdout_of(&rotate));
    let text = stdout_of(&rotate);
    assert!(
        text.contains("postgres://hooks:S3cretGeneratedByKeel") && text.contains("Dokploy caído"),
        "{text}"
    );

    let revoke = w.keel(
        &w.outside,
        &["db", "revoke", "db1", "hooks", "-y", "--json"],
    );
    assert_eq!(revoke.status.code(), Some(33));
    assert_eq!(json_of(&revoke)["error"]["kind"], "forbidden");
}
