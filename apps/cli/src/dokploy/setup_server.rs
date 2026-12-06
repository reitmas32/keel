//! `plan setup-server`: runs Dokploy's «Setup Server» on a remote server that
//! is already registered in Dokploy, over SSH as an admin user with sudo.
//!
//! The plan keeps the sha256 of Dokploy's script, never the script or a secret.
//! At apply time the sudo password is typed without echo and only travels on
//! the stdin of `sudo -S`: never in argv, the plan, the audit log or the output.
//! The host key comes from known_hosts; a new one is shown and must be accepted.

use crate::dokploy::{
    client::{DokployClient, ReadOperation},
    logs::Redactor,
    plan::{self, Plan, PlannedAction},
};
use crate::failure::{Kind, fail, fail_with};
use crate::ui;
use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

/// The user Dokploy deploys as: no sudo, gets the docker and dokploy-mgmt groups.
pub const DEPLOY_USER: &str = "deployer";
const DAEMON_JSON: &str = "/etc/docker/daemon.json";
const HEREDOC_MARK: &str = "KEEL_EOF_5f0c2a9e";

/// Where Swarm announces itself when keel initializes it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum SwarmAdvertise {
    /// The server's Tailscale IPv4 (`tailscale ip -4`).
    Tailscale,
}

/// A remote server as Dokploy knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub port: u16,
}

/// The server whose id or name (case-insensitive) is `query`, from `server.all`.
pub fn pick_server(servers: &Value, query: &str) -> Result<ServerInfo> {
    let query = query.trim();
    let all: Vec<&Value> = servers.as_array().into_iter().flatten().collect();
    let by_id: Vec<&&Value> = all
        .iter()
        .filter(|s| s.get("serverId").and_then(Value::as_str) == Some(query))
        .collect();
    let matches = if by_id.is_empty() {
        all.iter()
            .filter(|s| {
                s.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(query))
            })
            .collect()
    } else {
        by_id
    };
    let server = match matches.as_slice() {
        [only] => **only,
        [] => {
            return Err(fail(
                Kind::ServiceNotFound,
                format!(
                    "ningún servidor de Dokploy coincide con {query:?}; mira `keel get servers` (dar de alta el server es un paso aparte)"
                ),
            ));
        }
        _ => {
            return Err(fail(
                Kind::ServiceAmbiguous,
                format!("{query:?} coincide con varios servidores; usa el id del servidor"),
            ));
        }
    };
    let field = |key: &str| {
        server
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let id = field("serverId").context("el servidor de Dokploy no trae serverId")?;
    let name = field("name").unwrap_or_else(|| id.clone());
    let ip = field("ipAddress").with_context(|| {
        format!("el servidor {name} no tiene ipAddress en Dokploy; complétalo en el panel")
    })?;
    let port = match server.get("port") {
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
            .context("el puerto SSH del servidor en Dokploy no es válido")?,
        Some(Value::String(s)) => s
            .trim()
            .parse()
            .context("el puerto SSH del servidor en Dokploy no es válido")?,
        _ => 22,
    };
    Ok(ServerInfo { id, name, ip, port })
}

/// `--host` only confirms the IP Dokploy has; a different one is refused.
pub fn check_host(server: &ServerInfo, host: Option<&str>) -> Result<()> {
    match host.map(str::trim) {
        Some(host) if !host.is_empty() && host != server.ip => Err(fail(
            Kind::Refused,
            format!(
                "--host {host} no coincide con la IP que Dokploy tiene para {} ({}); revisa el server en el panel",
                server.name, server.ip
            ),
        )),
        _ => Ok(()),
    }
}

/// The script from a `server.getDefaultCommand` answer (a string, or `{command}`).
pub fn script_from_response(response: &Value) -> Result<String> {
    let script = response
        .as_str()
        .or_else(|| response.get("command").and_then(Value::as_str))
        .unwrap_or_default();
    if script.trim().is_empty() || !script.contains("docker") {
        bail!("Dokploy no devolvió el script de Setup Server (server.getDefaultCommand)");
    }
    Ok(script.to_owned())
}

/// The script must be the one that was reviewed in the plan.
pub fn ensure_same_script(planned_sha256: &str, script: &str) -> Result<()> {
    if plan::content_sha256(script) != planned_sha256 {
        return Err(fail(
            Kind::Drift,
            "el script de Setup Server de Dokploy cambió desde que se creó el plan (¿se actualizó Dokploy?); crea y revisa un plan nuevo",
        ));
    }
    Ok(())
}

/// `daemon.json` with json-file log rotation (10 MB × 3) and everything else
/// kept, or `None` when it already has it. Log options of another log driver
/// are dropped, as json-file would refuse them.
pub fn merge_daemon_json(existing: Option<&str>) -> Result<Option<String>> {
    let current: Map<String, Value> = match existing.map(str::trim) {
        None | Some("") => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text)
            .context("/etc/docker/daemon.json no es JSON válido; corrígelo a mano antes")?
        {
            Value::Object(map) => map,
            _ => bail!("/etc/docker/daemon.json no es un objeto JSON; corrígelo a mano antes"),
        },
    };
    let mut next = current.clone();
    let same_driver = current
        .get("log-driver")
        .is_none_or(|d| d.as_str() == Some("json-file"));
    let mut opts = match (same_driver, current.get("log-opts")) {
        (true, Some(Value::Object(opts))) => opts.clone(),
        _ => Map::new(),
    };
    opts.insert("max-size".into(), json!("10m"));
    opts.insert("max-file".into(), json!("3"));
    next.insert("log-driver".into(), json!("json-file"));
    next.insert("log-opts".into(), Value::Object(opts));
    if next == current && existing.is_some() {
        return Ok(None);
    }
    Ok(Some(format!("{}\n", serde_json::to_string_pretty(&next)?)))
}

/// What `server.validate` found: every boolean (nested ones as `a.b`) and the
/// ones that are false.
pub fn validation_checks(response: &Value) -> (Map<String, Value>, Vec<String>) {
    fn walk(
        prefix: &str,
        value: &Value,
        checks: &mut Map<String, Value>,
        failed: &mut Vec<String>,
    ) {
        if let Value::Object(map) = value {
            for (key, value) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match value {
                    Value::Bool(ok) => {
                        checks.insert(path.clone(), json!(ok));
                        if !ok {
                            failed.push(path);
                        }
                    }
                    Value::String(s) if key.eq_ignore_ascii_case("version") => {
                        checks.insert(path, json!(s));
                    }
                    Value::Object(_) => walk(&path, value, checks, failed),
                    _ => {}
                }
            }
        }
    }
    let mut checks = Map::new();
    let mut failed = Vec::new();
    walk("", response, &mut checks, &mut failed);
    (checks, failed)
}

/// What the apply does, in order, for the plan summary.
pub fn steps(swarm: Option<SwarmAdvertise>) -> Vec<String> {
    let mut steps = vec![
        "GET server.getDefaultCommand y comprobar que el script es el del plan (sha256)".to_owned(),
        format!("{DAEMON_JSON}: log-driver json-file con max-size 10m y max-file 3, sin borrar lo demás (backup .bak-<fecha> si cambia)"),
        format!("groupadd -f dokploy-mgmt; /etc/dokploy root:dokploy-mgmt 2770; {DEPLOY_USER} en dokploy-mgmt"),
        "correr el script de Setup Server de Dokploy como root (archivo temporal, stdin cerrado, se borra al final)".to_owned(),
        format!("usermod -aG docker {DEPLOY_USER}"),
    ];
    if swarm == Some(SwarmAdvertise::Tailscale) {
        steps.push(
            "si Swarm no está activo: docker swarm init --advertise-addr <tailscale ip -4>".into(),
        );
    }
    steps.push("GET server.validate: falla si algo sale en false".into());
    steps
}

// ------------------------------------------------------------------ plan time

pub struct PlanArgs<'a> {
    pub server: &'a str,
    pub ssh_key: &'a Path,
    pub ssh_user: &'a str,
    pub host: Option<&'a str>,
    pub swarm_advertise: Option<SwarmAdvertise>,
}

pub async fn plan_action(client: &DokployClient, args: PlanArgs<'_>) -> Result<PlannedAction> {
    let ssh_key = check_key_path(args.ssh_key)?;
    let user = args.ssh_user.trim();
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        bail!("--ssh-user {user:?} no es un usuario válido");
    }
    if user == "root" {
        return Err(fail(
            Kind::Refused,
            "root no entra por SSH: usa un admin con sudo (opsadmin por defecto)",
        ));
    }
    let servers = client.get(ReadOperation::Servers, &[]).await?;
    let server = pick_server(&servers, args.server)?;
    check_host(&server, args.host)?;
    let script = fetch_script(client, &server.id).await?;
    Ok(PlannedAction::SetupServer {
        server_id: server.id,
        server_name: server.name,
        host: server.ip,
        ssh_port: server.port,
        ssh_user: user.to_owned(),
        ssh_key: ssh_key.display().to_string(),
        script_sha256: plan::content_sha256(&script),
        script_lines: script.lines().count(),
        swarm_advertise: args.swarm_advertise,
    })
}

async fn fetch_script(client: &DokployClient, server_id: &str) -> Result<String> {
    let response = client
        .get_procedure("server.getDefaultCommand", &[("serverId", server_id)])
        .await?;
    script_from_response(&response)
}

/// The private key's absolute path. Only the path is ever used.
fn check_key_path(path: &Path) -> Result<PathBuf> {
    if path.extension().is_some_and(|e| e == "pub") {
        bail!("--ssh-key debe ser la llave privada, no la .pub");
    }
    let path = fs::canonicalize(path)
        .with_context(|| format!("no se encontró la llave {}", path.display()))?;
    if !path.is_file() {
        bail!("--ssh-key {} no es un archivo", path.display());
    }
    Ok(path)
}

// ----------------------------------------------------------------- apply time

/// Everything checked before the plan is claimed: a refusal here leaves it runnable.
pub struct Prepared {
    script: String,
    conn: Connection,
    sudo_password: Option<String>,
    host_key: &'static str,
}

/// The `SetupServer` fields of a plan.
struct Spec<'a> {
    server_id: &'a str,
    server_name: &'a str,
    host: &'a str,
    port: u16,
    user: &'a str,
    key: &'a str,
    script_sha256: &'a str,
    swarm: Option<SwarmAdvertise>,
}

fn spec(plan: &Plan) -> Result<Spec<'_>> {
    match &plan.action {
        PlannedAction::SetupServer {
            server_id,
            server_name,
            host,
            ssh_port,
            ssh_user,
            ssh_key,
            script_sha256,
            swarm_advertise,
            ..
        } => Ok(Spec {
            server_id,
            server_name,
            host,
            port: *ssh_port,
            user: ssh_user,
            key: ssh_key,
            script_sha256,
            swarm: *swarm_advertise,
        }),
        _ => bail!("el plan no es un setup-server"),
    }
}

pub async fn prepare(client: &DokployClient, plan: &Plan) -> Result<Prepared> {
    let spec = spec(plan)?;
    if !Path::new(spec.key).is_file() {
        bail!("no se encontró la llave {}", spec.key);
    }
    let script = fetch_script(client, spec.server_id).await?;
    ensure_same_script(spec.script_sha256, &script)?;
    let host_key = ensure_known_host(spec.host, spec.port)?;
    let conn = Connection::open(spec.user, spec.host, spec.port, Path::new(spec.key))?;
    let sudo_password = if conn.sudo_without_password()? {
        None
    } else {
        if !ui::interactive() {
            return Err(fail(
                Kind::MissingInput,
                "falta la contraseña de sudo: corre apply en una terminal interactiva",
            ));
        }
        let password = ui::secret(&format!(
            "Contraseña de sudo de {}@{}",
            spec.user, spec.host
        ))?;
        if !conn.check_sudo(&password)? {
            return Err(fail(
                Kind::Auth,
                format!(
                    "sudo rechazó la contraseña de {}; no se cambió nada",
                    spec.user
                ),
            ));
        }
        Some(password)
    };
    Ok(Prepared {
        script,
        conn,
        sudo_password,
        host_key,
    })
}

pub async fn execute(
    client: &DokployClient,
    state: &Path,
    plan: &Plan,
    prepared: Prepared,
) -> Result<Value> {
    let spec = spec(plan)?;
    let Prepared {
        script,
        conn,
        sudo_password,
        host_key,
    } = prepared;
    let root = Root {
        conn: &conn,
        password: sudo_password.as_deref(),
        redactor: Redactor::new(sudo_password.clone()),
    };
    let copy = save_script_copy(state, spec.server_id, &script)?;
    let mut done = Map::new();
    done.insert("script_copy".into(), json!(copy));
    done.insert("host_key".into(), json!(host_key));

    let result: Result<()> = (|| {
        progress("daemon.json: rotación de logs");
        done.insert("daemon_json".into(), daemon_json(&root)?);

        progress("grupo dokploy-mgmt y /etc/dokploy");
        root.run(
            &format!("set -eu\ngroupadd -f dokploy-mgmt\ninstall -d -o root -g dokploy-mgmt -m 2770 /etc/dokploy\nusermod -aG dokploy-mgmt {DEPLOY_USER}\n"),
            false,
        )
        .context("falló preparar dokploy-mgmt y /etc/dokploy")?;
        done.insert("dokploy_mgmt".into(), json!("ok"));

        progress("script de Setup Server de Dokploy (unos minutos)");
        root.run(&script, true)
            .context("falló el script de Setup Server de Dokploy")?;
        done.insert("setup_script".into(), json!("ok"));

        root.run(&format!("usermod -aG docker {DEPLOY_USER}\n"), false)
            .with_context(|| format!("falló agregar {DEPLOY_USER} al grupo docker"))?;
        done.insert("docker_group".into(), json!("ok"));

        if spec.swarm == Some(SwarmAdvertise::Tailscale) {
            progress("Swarm anunciado en la IP de Tailscale");
            let out = root
                .run(SWARM_TAILSCALE, false)
                .context("falló asegurar Swarm en la IP de Tailscale")?;
            done.insert("swarm".into(), swarm_result(&out));
        }
        Ok(())
    })();
    conn.close();
    if let Err(error) = result {
        // The message (also what the audit log keeps) names the step; the
        // remote output, already redacted, only goes in the details.
        return Err(fail_with(
            Kind::Error,
            format!(
                "setup-server de {} se detuvo a medias: {error}",
                spec.server_name
            ),
            json!({"done": done, "output_tail": format!("{error:#}")}),
        ));
    }

    progress("server.validate");
    let response = client
        .get_procedure("server.validate", &[("serverId", spec.server_id)])
        .await
        .context("el setup terminó pero falló server.validate")?;
    let (checks, failed) = validation_checks(&response);
    let mut output = json!({
        "ok": failed.is_empty(), "plan_id": plan.id, "operation": plan.action.operation_name(),
        "server": spec.server_name, "server_id": spec.server_id, "steps": done,
        "validate": checks,
    });
    if !failed.is_empty() {
        return Err(fail_with(
            Kind::Error,
            format!("Dokploy valida el server con fallas: {}", failed.join(", ")),
            output,
        ));
    }
    output["next_step"] = json!("el server ya puede recibir despliegues desde Dokploy");
    Ok(output)
}

fn progress(step: &str) {
    eprintln!("» {step}");
}

/// Keeps a copy of what ran, owner-only, under the state dir.
fn save_script_copy(state: &Path, server_id: &str, script: &str) -> Result<PathBuf> {
    let directory = state.join("setup-server");
    fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    let safe: String = server_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = directory.join(format!(
        "{safe}-{}.sh",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ")
    ));
    crate::dokploy::commands::write_private(&path, script.as_bytes())?;
    Ok(path)
}

const SWARM_TAILSCALE: &str = r#"set -eu
ip=$(tailscale ip -4 2>/dev/null | head -n1)
[ -n "$ip" ] || { echo "tailscale ip -4 no da una IP: ¿el server está en la tailnet?" >&2; exit 1; }
state=$(docker info --format '{{.Swarm.LocalNodeState}}')
if [ "$state" = active ]; then
  echo "KEEL_SWARM already $(docker info --format '{{.Swarm.NodeAddr}}') $ip"
else
  docker swarm init --advertise-addr "$ip" >/dev/null
  echo "KEEL_SWARM initialized $ip $ip"
fi
"#;

fn swarm_result(output: &str) -> Value {
    let Some(line) = output.lines().find_map(|l| l.strip_prefix("KEEL_SWARM ")) else {
        return json!({"state": "unknown"});
    };
    let parts: Vec<&str> = line.split_whitespace().collect();
    let (state, node, tailscale) = (
        parts.first().copied().unwrap_or_default(),
        parts.get(1).copied().unwrap_or_default(),
        parts.get(2).copied().unwrap_or_default(),
    );
    let mut result = json!({"state": state, "node_addr": node, "tailscale_ip": tailscale});
    if state == "already" && node != tailscale {
        result["warning"] = json!(format!(
            "Swarm ya estaba activo anunciado en {node}, no en la IP de Tailscale; keel no lo cambia"
        ));
    }
    result
}

fn daemon_json(root: &Root<'_>) -> Result<Value> {
    let read = root
        .capture(&format!(
            "if [ -f {DAEMON_JSON} ]; then echo KEEL_PRESENT; cat {DAEMON_JSON}; else echo KEEL_ABSENT; fi\n"
        ))
        .context("no se pudo leer /etc/docker/daemon.json")?;
    let existing = if let Some(rest) = read.strip_prefix("KEEL_PRESENT\n") {
        Some(rest.to_owned())
    } else if read.starts_with("KEEL_ABSENT") {
        None
    } else {
        bail!("respuesta inesperada al leer /etc/docker/daemon.json");
    };
    let Some(next) = merge_daemon_json(existing.as_deref())? else {
        return Ok(json!({"changed": false}));
    };
    let out = root
        .run(
            &daemon_json_write_script(existing.as_deref(), &next, &stamp())?,
            false,
        )
        .context("no se pudo escribir /etc/docker/daemon.json")?;
    let backup = out
        .lines()
        .find_map(|l| l.strip_prefix("KEEL_BAK "))
        .map(str::to_owned);
    Ok(json!({
        "changed": true, "backup": backup,
        "note": "si Docker ya corría, la rotación aplica a los contenedores nuevos después de reiniciar Docker; keel no lo reinicia"
    }))
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string()
}

/// Writes `next` only if the file is still what was read, with a backup.
pub fn daemon_json_write_script(existing: Option<&str>, next: &str, stamp: &str) -> Result<String> {
    if next.contains(HEREDOC_MARK) {
        bail!("el daemon.json nuevo contiene el delimitador interno");
    }
    let guard = match existing {
        Some(content) => format!(
            "echo '{}  {DAEMON_JSON}' | sha256sum -c --status || {{ echo 'daemon.json cambió mientras keel lo leía' >&2; exit 1; }}\n",
            plan::content_sha256(content)
        ),
        None => format!(
            "[ ! -e {DAEMON_JSON} ] || {{ echo 'daemon.json apareció mientras keel lo leía' >&2; exit 1; }}\n"
        ),
    };
    let body = if next.ends_with('\n') {
        next.to_owned()
    } else {
        format!("{next}\n")
    };
    Ok(format!(
        "set -eu\nmkdir -p /etc/docker\n{guard}\
         if [ -f {DAEMON_JSON} ]; then cp -p {DAEMON_JSON} {DAEMON_JSON}.bak-{stamp}; echo \"KEEL_BAK {DAEMON_JSON}.bak-{stamp}\"; fi\n\
         n=$(mktemp /etc/docker/.daemon.json.XXXXXX)\n\
         cat > \"$n\" <<'{HEREDOC_MARK}'\n{body}{HEREDOC_MARK}\n\
         chmod 644 \"$n\"\nmv \"$n\" {DAEMON_JSON}\n"
    ))
}

// ---------------------------------------------------------------------- ssh

/// The remote command for a root script: `sudo` reads the password from the
/// first line of stdin (`-k` so it always does, `-p ''` so it prints nothing),
/// then the script is copied to a temp file and run with stdin closed, so
/// nothing it runs can read the rest. No secret is part of this command.
pub fn root_command(with_password: bool) -> String {
    let inner = "f=$(mktemp) && cat > \"$f\" && DEBIAN_FRONTEND=noninteractive bash \"$f\" </dev/null; r=$?; rm -f \"$f\"; exit $r";
    if with_password {
        format!("sudo -k -S -p '' bash -c '{inner}'")
    } else {
        format!("sudo -n bash -c '{inner}'")
    }
}

/// What goes on stdin with `root_command`: the password line, then the script.
pub fn root_stdin(password: Option<&str>, script: &str) -> String {
    match password {
        Some(password) => format!("{password}\n{script}"),
        None => script.to_owned(),
    }
}

/// An SSH master connection (ControlMaster) every command of the apply shares.
pub struct Connection {
    user: String,
    host: String,
    port: u16,
    control_dir: PathBuf,
    open: bool,
}

impl Connection {
    fn control_path(&self) -> PathBuf {
        self.control_dir.join("c")
    }

    fn destination(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    /// Arguments of the master: key only, known_hosts strictly checked.
    pub fn master_args(&self, key: &Path) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-M".into(),
            "-S".into(),
            self.control_path().display().to_string(),
            "-o".into(),
            "ControlPersist=15m".into(),
            "-f".into(),
            "-N".into(),
            "-i".into(),
            key.display().to_string(),
        ];
        for option in [
            "IdentitiesOnly=yes",
            "StrictHostKeyChecking=yes",
            "PasswordAuthentication=no",
            "KbdInteractiveAuthentication=no",
            "ConnectTimeout=10",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=4",
            "LogLevel=ERROR",
        ] {
            args.push("-o".into());
            args.push(option.into());
        }
        args.extend(["-p".into(), self.port.to_string(), self.destination()]);
        args
    }

    /// Arguments of one command over the master.
    pub fn command_args(&self, remote_command: &str) -> Vec<String> {
        vec![
            "-S".into(),
            self.control_path().display().to_string(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-p".into(),
            self.port.to_string(),
            self.destination(),
            remote_command.into(),
        ]
    }

    fn new(user: &str, host: &str, port: u16) -> Result<Self> {
        let control_dir = std::env::temp_dir().join(format!(
            "keel-ssh-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        fs::create_dir(&control_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            user: user.into(),
            host: host.into(),
            port,
            control_dir,
            open: false,
        })
    }

    fn open(user: &str, host: &str, port: u16, key: &Path) -> Result<Self> {
        let mut conn = Self::new(user, host, port)?;
        let output = Command::new("ssh")
            .args(conn.master_args(key))
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("no se pudo ejecutar ssh")?;
        if !output.status.success() {
            return Err(fail(
                Kind::Network,
                format!(
                    "no se pudo entrar por SSH como {user}@{host}:{port}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        conn.open = true;
        Ok(conn)
    }

    fn run_raw(&self, remote_command: &str, stdin: &str) -> Result<(bool, String, String)> {
        let mut child = Command::new("ssh")
            .args(self.command_args(remote_command))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("no se pudo ejecutar ssh")?;
        child
            .stdin
            .take()
            .context("ssh sin stdin")?
            .write_all(stdin.as_bytes())?;
        let output = child.wait_with_output()?;
        Ok((
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    /// Whether `sudo` runs without a password (then none is asked or sent).
    fn sudo_without_password(&self) -> Result<bool> {
        Ok(self.run_raw("sudo -k -n true", "")?.0)
    }

    fn check_sudo(&self, password: &str) -> Result<bool> {
        Ok(self
            .run_raw("sudo -k -S -p '' true", &format!("{password}\n"))?
            .0)
    }

    fn close(&self) {
        if self.open {
            let _ = Command::new("ssh")
                .args([
                    "-S",
                    &self.control_path().display().to_string(),
                    "-O",
                    "exit",
                ])
                .arg(self.destination())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
        self.open = false;
        let _ = fs::remove_dir_all(&self.control_dir);
    }
}

/// Runs scripts as root over the connection.
struct Root<'a> {
    conn: &'a Connection,
    password: Option<&'a str>,
    redactor: Redactor,
}

impl Root<'_> {
    /// Runs `script` as root; with `stream`, its output goes to stderr as it
    /// comes. Returns stdout. On failure, the last lines of output.
    fn run(&self, script: &str, stream: bool) -> Result<String> {
        let mut child = Command::new("ssh")
            .args(
                self.conn
                    .command_args(&root_command(self.password.is_some())),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("no se pudo ejecutar ssh")?;
        let mut stdin = child.stdin.take().context("ssh sin stdin")?;
        let input = root_stdin(self.password, script);
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let stdout_text = Arc::new(Mutex::new(String::new()));
        let mut readers = Vec::new();
        let pipes: [(Box<dyn Read + Send>, bool); 2] = [
            (
                Box::new(child.stdout.take().context("ssh sin stdout")?),
                true,
            ),
            (
                Box::new(child.stderr.take().context("ssh sin stderr")?),
                false,
            ),
        ];
        for (pipe, is_stdout) in pipes {
            let tail = Arc::clone(&tail);
            let stdout_text = Arc::clone(&stdout_text);
            let redactor = Redactor::new(self.password.map(str::to_owned));
            readers.push(std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let line = redactor.redact(&line);
                    if is_stdout {
                        let mut text = stdout_text.lock().unwrap();
                        text.push_str(&line);
                        text.push('\n');
                    }
                    if stream {
                        eprintln!("    {line}");
                    }
                    let mut tail = tail.lock().unwrap();
                    tail.push_back(line);
                    if tail.len() > 15 {
                        tail.pop_front();
                    }
                }
            }));
        }
        let _ = writer.join();
        for reader in readers {
            let _ = reader.join();
        }
        let status = child.wait()?;
        if !status.success() {
            let tail: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
            return Err(anyhow!("{}", tail.join("\n")));
        }
        let text = stdout_text.lock().unwrap().clone();
        Ok(text)
    }

    /// Runs `script` as root and returns its stdout exactly as printed.
    fn capture(&self, script: &str) -> Result<String> {
        let (ok, stdout, stderr) = self.conn.run_raw(
            &root_command(self.password.is_some()),
            &root_stdin(self.password, script),
        )?;
        if !ok {
            bail!("{}", self.redactor.redact(stderr.trim()));
        }
        Ok(stdout)
    }
}

// --------------------------------------------------------------- known_hosts

/// The name ssh looks up in known_hosts.
pub fn known_hosts_name(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    }
}

/// Host keys from `ssh-keyscan` output, without comments.
pub fn scanned_keys(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| l.split_whitespace().count() >= 3)
        .map(str::to_owned)
        .collect()
}

fn known_hosts_file() -> Result<PathBuf> {
    Ok(directories::BaseDirs::new()
        .context("no se encontró el directorio home")?
        .home_dir()
        .join(".ssh")
        .join("known_hosts"))
}

/// The host must be in known_hosts. A new one is scanned, its fingerprints are
/// shown and, only after an explicit yes, its keys are added.
fn ensure_known_host(host: &str, port: u16) -> Result<&'static str> {
    let name = known_hosts_name(host, port);
    let file = known_hosts_file()?;
    if file.is_file() {
        let found = Command::new("ssh-keygen")
            .args(["-F", &name, "-f"])
            .arg(&file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("no se pudo ejecutar ssh-keygen")?;
        if found.success() {
            return Ok("known_hosts");
        }
    }
    let scan = Command::new("ssh-keyscan")
        .args(["-T", "10", "-p", &port.to_string(), host])
        .stderr(Stdio::null())
        .output()
        .context("no se pudo ejecutar ssh-keyscan")?;
    let keys = scanned_keys(&String::from_utf8_lossy(&scan.stdout));
    if keys.is_empty() {
        return Err(fail(
            Kind::Network,
            format!("ssh-keyscan no obtuvo la llave de host de {name}"),
        ));
    }
    let mut fingerprint = Command::new("ssh-keygen")
        .args(["-l", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("no se pudo ejecutar ssh-keygen")?;
    fingerprint
        .stdin
        .take()
        .context("ssh-keygen sin stdin")?
        .write_all(format!("{}\n", keys.join("\n")).as_bytes())?;
    let fingerprints =
        String::from_utf8_lossy(&fingerprint.wait_with_output()?.stdout).into_owned();
    if !ui::interactive() {
        return Err(fail_with(
            Kind::MissingInput,
            format!(
                "{name} no está en {}: confirma su huella corriendo apply en una terminal interactiva",
                file.display()
            ),
            json!({"fingerprints": fingerprints.lines().collect::<Vec<_>>()}),
        ));
    }
    eprintln!("{name} no está en {}. Sus huellas:", file.display());
    for line in fingerprints.lines() {
        eprintln!("  {line}");
    }
    eprintln!(
        "Compáralas con las del server (p. ej. en su consola: ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub)."
    );
    if !ui::confirm("¿Confías en esta llave de host y la agrego a known_hosts?")? {
        return Err(fail(
            Kind::Cancelled,
            "huella no aceptada; no se cambió nada",
        ));
    }
    if let Some(parent) = file.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    let mut known = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .with_context(|| format!("no se pudo abrir {}", file.display()))?;
    for key in &keys {
        // ssh-keyscan names a non-22 port host as [host]:port already.
        writeln!(known, "{key}")?;
    }
    Ok("accepted_new")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers() -> Value {
        json!([
            {"serverId": "7jfrQkT_2tufPr9wV8qgc", "name": "dev2", "ipAddress": "203.0.113.7", "port": 22},
            {"serverId": "abc", "name": "Prod1", "ipAddress": "203.0.113.8", "port": "2222"},
            {"serverId": "dup1", "name": "twin", "ipAddress": "203.0.113.9"},
            {"serverId": "dup2", "name": "twin", "ipAddress": "203.0.113.10"},
            {"serverId": "noip", "name": "blank", "ipAddress": ""}
        ])
    }

    #[test]
    fn servers_resolve_by_id_or_name() {
        let by_id = pick_server(&servers(), "7jfrQkT_2tufPr9wV8qgc").unwrap();
        assert_eq!(by_id.name, "dev2");
        assert_eq!(by_id.ip, "203.0.113.7");
        assert_eq!(by_id.port, 22);
        let by_name = pick_server(&servers(), "prod1").unwrap();
        assert_eq!(by_name.id, "abc");
        assert_eq!(by_name.port, 2222);
        assert_eq!(
            pick_server(&servers(), "twin").unwrap_err().to_string(),
            "\"twin\" coincide con varios servidores; usa el id del servidor"
        );
        assert!(pick_server(&servers(), "dup2").is_ok());
        assert!(pick_server(&servers(), "nope").is_err());
        assert!(pick_server(&servers(), "blank").is_err());
    }

    #[test]
    fn host_must_match_dokploy() {
        let server = pick_server(&servers(), "dev2").unwrap();
        assert!(check_host(&server, None).is_ok());
        assert!(check_host(&server, Some("203.0.113.7")).is_ok());
        assert!(check_host(&server, Some("203.0.113.70")).is_err());
    }

    #[test]
    fn a_different_script_is_drift() {
        let script = "#!/bin/bash\ncurl -sSL https://get.docker.com | sh\n";
        let sha = plan::content_sha256(script);
        assert!(ensure_same_script(&sha, script).is_ok());
        let error = ensure_same_script(&sha, "#!/bin/bash\necho docker v2\n").unwrap_err();
        let failure = error.downcast_ref::<crate::failure::Failure>().unwrap();
        assert_eq!(failure.kind, Kind::Drift);
    }

    #[test]
    fn script_comes_as_string_or_object() {
        assert!(script_from_response(&json!("install docker")).is_ok());
        assert!(script_from_response(&json!({"command": "install docker"})).is_ok());
        assert!(script_from_response(&json!("")).is_err());
        assert!(script_from_response(&json!({"x": 1})).is_err());
    }

    #[test]
    fn daemon_json_keeps_registries_and_adds_rotation() {
        let existing =
            r#"{"insecure-registries": ["registry.internal:5000"], "log-opts": {"labels": "app"}}"#;
        let next = merge_daemon_json(Some(existing)).unwrap().unwrap();
        let next: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(next["insecure-registries"][0], "registry.internal:5000");
        assert_eq!(next["log-driver"], "json-file");
        assert_eq!(next["log-opts"]["max-size"], "10m");
        assert_eq!(next["log-opts"]["max-file"], "3");
        assert_eq!(next["log-opts"]["labels"], "app");
        // Already rotated: nothing to write.
        assert_eq!(merge_daemon_json(Some(&next.to_string())).unwrap(), None);
    }

    #[test]
    fn daemon_json_from_nothing_and_other_drivers() {
        for missing in [None, Some(""), Some("  \n")] {
            let next: Value =
                serde_json::from_str(&merge_daemon_json(missing).unwrap().unwrap()).unwrap();
            assert_eq!(
                next,
                json!({"log-driver": "json-file", "log-opts": {"max-size": "10m", "max-file": "3"}})
            );
        }
        let journald = r#"{"log-driver": "journald", "log-opts": {"tag": "x"}, "mtu": 1400}"#;
        let next: Value =
            serde_json::from_str(&merge_daemon_json(Some(journald)).unwrap().unwrap()).unwrap();
        assert_eq!(next["mtu"], 1400);
        assert!(next["log-opts"].get("tag").is_none());
        assert!(merge_daemon_json(Some("not json")).is_err());
        assert!(merge_daemon_json(Some("[1]")).is_err());
    }

    #[test]
    fn daemon_json_write_checks_what_was_read() {
        let script =
            daemon_json_write_script(Some("{}"), "{\"a\": 1}\n", "20261205-010203").unwrap();
        assert!(script.contains(&plan::content_sha256("{}")));
        assert!(script.contains("/etc/docker/daemon.json.bak-20261205-010203"));
        let fresh = daemon_json_write_script(None, "{}", "s").unwrap();
        assert!(fresh.contains("[ ! -e /etc/docker/daemon.json ]"));
        assert!(daemon_json_write_script(None, HEREDOC_MARK, "s").is_err());
    }

    #[test]
    fn the_password_never_goes_in_argv_or_the_plan() {
        let password = "s3cr3t-sudo-pass";
        let conn = Connection {
            user: "opsadmin".into(),
            host: "203.0.113.7".into(),
            port: 22,
            control_dir: PathBuf::from("/tmp/keel-ssh-test"),
            open: false,
        };
        let mut argv = conn.master_args(Path::new("/home/me/.ssh/dev2"));
        argv.extend(conn.command_args(&root_command(true)));
        argv.extend(conn.command_args(&root_command(false)));
        assert!(argv.iter().all(|a| !a.contains(password)));
        assert!(argv.iter().any(|a| a == "StrictHostKeyChecking=yes"));
        assert!(!argv.iter().any(|a| a.contains("StrictHostKeyChecking=no")));
        assert!(root_command(true).starts_with("sudo -k -S -p '' "));
        let stdin = root_stdin(Some(password), "echo hi\n");
        assert_eq!(stdin, format!("{password}\necho hi\n"));
        assert_eq!(root_stdin(None, "echo hi\n"), "echo hi\n");

        let plan = Plan::new(
            "org".into(),
            "prod".into(),
            PlannedAction::SetupServer {
                server_id: "7jfrQkT_2tufPr9wV8qgc".into(),
                server_name: "dev2".into(),
                host: "203.0.113.7".into(),
                ssh_port: 22,
                ssh_user: "opsadmin".into(),
                ssh_key: "/home/me/.ssh/dev2".into(),
                script_sha256: plan::content_sha256("docker"),
                script_lines: 1,
                swarm_advertise: Some(SwarmAdvertise::Tailscale),
            },
            300,
        )
        .unwrap();
        let stored = serde_json::to_string(&plan).unwrap();
        assert!(!stored.to_lowercase().contains("password"));
        let shown = plan.safe_output().to_string();
        assert!(shown.contains("7jfrQkT_2tufPr9wV8qgc"));
        assert!(!shown.contains(password));
        assert!(plan::request_body(&plan).is_err());
    }

    #[test]
    fn validate_fails_on_any_false() {
        let ok = json!({"docker": {"enabled": true, "version": "28.1"}, "isDokployNetworkInstalled": true, "isSwarmInstalled": true});
        let (checks, failed) = validation_checks(&ok);
        assert!(failed.is_empty());
        assert_eq!(checks["docker.version"], "28.1");
        let bad = json!({"docker": {"enabled": true}, "isSwarmInstalled": false, "dockerGroupMember": false});
        let (_, failed) = validation_checks(&bad);
        assert_eq!(
            failed,
            vec![
                "dockerGroupMember".to_owned(),
                "isSwarmInstalled".to_owned()
            ]
        );
    }

    #[test]
    fn keyscan_and_known_hosts_names() {
        assert_eq!(known_hosts_name("203.0.113.7", 22), "203.0.113.7");
        assert_eq!(known_hosts_name("203.0.113.7", 2222), "[203.0.113.7]:2222");
        let out = "# 203.0.113.7:22 SSH-2.0-OpenSSH_9.6\n203.0.113.7 ssh-ed25519 AAAAC3Nz\n\n";
        assert_eq!(
            scanned_keys(out),
            vec!["203.0.113.7 ssh-ed25519 AAAAC3Nz".to_owned()]
        );
    }

    #[test]
    fn swarm_mismatch_warns() {
        assert_eq!(
            swarm_result("KEEL_SWARM initialized 100.64.0.5 100.64.0.5\n")["state"],
            "initialized"
        );
        let already = swarm_result("KEEL_SWARM already 203.0.113.7 100.64.0.5");
        assert!(already.get("warning").is_some());
    }
}
