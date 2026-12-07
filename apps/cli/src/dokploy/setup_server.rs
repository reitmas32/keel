//! `plan setup-server`: runs Dokploy's «Setup Server» on a remote server over
//! SSH as an admin user with sudo, registering the server in Dokploy first
//! (`sshKey.create` + `server.create`) when it is not there yet.
//!
//! The plan keeps the sha256 of Dokploy's script (or, for a server it
//! registers, the fingerprint of deployer's key), never the script or a secret.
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
pub fn steps(
    swarm: Option<SwarmAdvertise>,
    register: Option<&ServerRegistration>,
    docker_version: Option<&str>,
) -> Vec<String> {
    let mut steps = Vec::new();
    match register {
        Some(r) => {
            steps.push(if r.ssh_key_exists {
                format!(
                    "usar la llave {} que ya está en Dokploy (misma pública)",
                    r.ssh_key_name
                )
            } else {
                format!(
                    "sshKey.create {} con la llave de {} (la privada se lee solo al aplicar)",
                    r.ssh_key_name, r.username
                )
            });
            steps.push(format!(
                "server.create (usuario {}, puerto {}, serverType deploy)",
                r.username, r.port
            ));
            steps.push(
                "GET server.getDefaultCommand del server nuevo (su sha256 queda en la salida)"
                    .to_owned(),
            );
        }
        None => steps.push(
            "GET server.getDefaultCommand y comprobar que el script es el del plan (sha256)"
                .to_owned(),
        ),
    }
    steps.extend([
        format!("{DAEMON_JSON}: log-driver json-file con max-size 10m y max-file 3, sin borrar lo demás (backup .bak-<fecha> si cambia)"),
        format!("groupadd -f dokploy-mgmt; /etc/dokploy root:dokploy-mgmt 2770; {DEPLOY_USER} en dokploy-mgmt"),
    ]);
    if swarm == Some(SwarmAdvertise::Tailscale) {
        // Docker and Swarm before Dokploy's script, which otherwise installs
        // Docker and runs its own `docker swarm init` on the public IP.
        steps.push(format!(
            "si Docker no está instalado y el OS es ubuntu o debian: instalarlo como lo haría el script de Dokploy (curl -s https://get.docker.com | sh -s -- --version <DOCKER_VERSION>), con la versión que el script calcula para ese OS{}; si falla, se aborta antes de Swarm y del script; en otro OS no se instala nada",
            match docker_version {
                Some(version) => format!(" (por defecto {version}; el script la cambia en algunos OS, p. ej. Ubuntu 26.04)"),
                None => " (se lee del script al aplicar)".to_owned(),
            }
        ));
        steps.push(SWARM_STEP.into());
    }
    steps.extend([
        "correr el script de Setup Server de Dokploy como root (archivo temporal, stdin cerrado, se borra al final)".to_owned(),
        format!("usermod -aG docker {DEPLOY_USER}"),
        DOKPLOY_TREE_STEP.to_owned(),
    ]);
    steps.push("GET server.validate: falla si algo sale en false".into());
    steps
}

const DOKPLOY_TREE_STEP: &str = "/etc/dokploy: grupo dokploy-mgmt con escritura (carpetas g+rwxs, archivos g+rw salvo acme.json, que Traefik exige en 600): el script de Dokploy crea las subcarpetas como root 755 y el primer deploy fallaría";

/// Dokploy's script creates /etc/dokploy/{compose,logs,…} as root 755 after
/// the group was set, so the deploy user could not write its first compose.
/// acme.json stays 600: Traefik refuses a certificate store anyone else reads.
pub const DOKPLOY_TREE_GROUP: &str = r#"set -eu
chgrp -R dokploy-mgmt /etc/dokploy
find /etc/dokploy -type d -exec chmod g+rwxs {} +
find /etc/dokploy -type f ! -name acme.json -exec chmod g+rw {} +
find /etc/dokploy -type f -name acme.json -exec chmod 600 {} +
"#;

const SWARM_STEP: &str = "antes del script de Dokploy: si Swarm no está activo, docker swarm init --advertise-addr <tailscale ip -4> (si ya está activo en otra IP, solo avisa: salir de Swarm rompería dokploy-network y Traefik; sin Docker todavía, se revisa después del script)";

/// The `DOCKER_VERSION=` Dokploy's script pins by default (it may change it per OS).
pub fn default_docker_version(script: &str) -> Option<String> {
    script.lines().find_map(|line| {
        line.trim()
            .strip_prefix("DOCKER_VERSION=")
            .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\''))
            .filter(|v| {
                !v.is_empty()
                    && v.chars()
                        .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
            })
            .map(str::to_owned)
    })
}

/// The start of Dokploy's script that resolves `OS_TYPE`, `OS_VERSION` and
/// `DOCKER_VERSION` (with its per-OS repins): everything before its first
/// `case "$OS_TYPE" in`. Running it changes nothing on a Debian-family host.
pub fn docker_preamble(script: &str) -> Result<String> {
    let mut preamble = String::new();
    let mut ended = false;
    for line in script.lines() {
        if line.trim_start().starts_with("case \"$OS_TYPE\" in") {
            ended = true;
            break;
        }
        preamble.push_str(line);
        preamble.push('\n');
    }
    if !ended
        || default_docker_version(&preamble).is_none()
        || !preamble.contains("OS_TYPE=")
        || !preamble.contains("OS_VERSION=")
    {
        bail!(
            "no se encontró en el script de Dokploy cómo calcula DOCKER_VERSION, OS_TYPE y OS_VERSION"
        );
    }
    Ok(preamble)
}

/// Installs Docker the way Dokploy's script would (same version, same
/// get.docker.com) when it is missing on ubuntu or debian; prints
/// `KEEL_DOCKER <state> <os> <version>`. Elsewhere it installs nothing.
pub fn docker_install_script(dokploy_script: &str) -> String {
    let preamble = match docker_preamble(dokploy_script) {
        Ok(preamble) => preamble,
        Err(error) => {
            // Without the version, Docker cannot be installed as Dokploy would.
            return format!(
                "if command -v docker >/dev/null 2>&1; then echo \"KEEL_DOCKER present - -\"; exit 0; fi\necho '{error}; no se instala Docker' >&2\nexit 1\n"
            );
        }
    };
    format!(
        r#"{preamble}
case "$OS_TYPE" in
ubuntu | debian) ;;
*) echo "KEEL_DOCKER skipped $OS_TYPE $DOCKER_VERSION"; exit 0 ;;
esac
if command -v docker >/dev/null 2>&1; then echo "KEEL_DOCKER present $OS_TYPE -"; exit 0; fi
if [ "$OS_TYPE" = "ubuntu" ] && [ "$OS_VERSION" = "24.10" ]; then
  echo "Docker no se instala automáticamente en Ubuntu 24.10 (el script de Dokploy tampoco lo hace)" >&2; exit 1
fi
curl -s https://get.docker.com | sh -s -- --version "$DOCKER_VERSION" 2>&1
if ! command -v docker >/dev/null 2>&1; then
  echo "falló instalar Docker $DOCKER_VERSION con get.docker.com en $OS_TYPE $OS_VERSION" >&2; exit 1
fi
i=0
until docker info >/dev/null 2>&1; do
  i=$((i + 1))
  if [ "$i" -ge 30 ]; then echo "Docker $DOCKER_VERSION se instaló pero no arranca" >&2; exit 1; fi
  sleep 1
done
echo "KEEL_DOCKER installed $OS_TYPE $DOCKER_VERSION"
"#
    )
}

fn docker_result(output: &str) -> Value {
    let Some(line) = output.lines().find_map(|l| l.strip_prefix("KEEL_DOCKER ")) else {
        return json!({"state": "unknown"});
    };
    let parts: Vec<&str> = line.split_whitespace().collect();
    let state = parts.first().copied().unwrap_or_default();
    let mut result = json!({
        "state": state, "os": parts.get(1).copied().unwrap_or_default(),
        "version": parts.get(2).copied().unwrap_or_default()
    });
    if state == "skipped" {
        result["warning"] = json!(
            "keel solo instala Docker antes del script en ubuntu y debian: en este OS lo instala el script de Dokploy, que puede anunciar Swarm en la IP pública"
        );
    }
    result
}

// ------------------------------------------------------------------ plan time

/// The Dokploy side of a plan: a server already registered, or one to register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerChoice {
    Existing(ServerInfo),
    Create { name: String, ip: String },
}

/// Uses the server `query` names if Dokploy has it (checking `--host`), or
/// decides to register it, which needs `--host` and an IP no other server has.
pub fn decide_server(servers: &Value, query: &str, host: Option<&str>) -> Result<ServerChoice> {
    match pick_server(servers, query) {
        Ok(server) => {
            check_host(&server, host)?;
            Ok(ServerChoice::Existing(server))
        }
        Err(error)
            if error
                .downcast_ref::<crate::failure::Failure>()
                .is_some_and(|f| f.kind == Kind::ServiceNotFound) =>
        {
            let name = query.trim();
            if name.is_empty()
                || name.len() > 63
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
            {
                bail!(
                    "{name:?} no es un nombre válido para un server nuevo (letras, números, . _ -)"
                );
            }
            let Some(ip) = host.map(str::trim).filter(|h| !h.is_empty()) else {
                return Err(fail(
                    Kind::MissingInput,
                    format!(
                        "{name} no está en Dokploy: para darlo de alta hace falta --host <IP de Tailscale> y --deployer-key <llave privada de deployer>"
                    ),
                ));
            };
            if let Some(other) = servers
                .as_array()
                .into_iter()
                .flatten()
                .find(|s| s.get("ipAddress").and_then(Value::as_str).map(str::trim) == Some(ip))
            {
                return Err(fail(
                    Kind::Refused,
                    format!(
                        "Dokploy ya tiene un server con la IP {ip} ({}); usa --server con su nombre o id",
                        other
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("sin nombre")
                    ),
                ));
            }
            Ok(ServerChoice::Create {
                name: name.to_owned(),
                ip: ip.to_owned(),
            })
        }
        Err(error) => Err(error),
    }
}

/// The name of the deployer key keel uploads for server `name`.
pub fn ssh_key_name(server: &str) -> String {
    format!("{server}-deploy")
}

/// The id and public key of the Dokploy SSH key called `name`, from `sshKey.all`.
pub fn find_ssh_key(keys: &Value, name: &str) -> Option<(String, Option<String>)> {
    keys.as_array()
        .into_iter()
        .flatten()
        .find(|k| k.get("name").and_then(Value::as_str) == Some(name))
        .and_then(|k| {
            let id = k
                .get("sshKeyId")
                .or_else(|| k.get("id"))
                .and_then(Value::as_str)?;
            let public = k
                .get("publicKey")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((id.to_owned(), public))
        })
}

/// Same key type and body, ignoring the comment.
pub fn same_public_key(a: &str, b: &str) -> bool {
    fn key(k: &str) -> Vec<&str> {
        k.split_whitespace().take(2).collect()
    }
    let (a, b) = (key(a), key(b));
    a.len() == 2 && a == b
}

/// Dokploy's server record for a server keel registers. Only the path and the
/// fingerprint of the deployer key are kept; its private part is read at apply.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerRegistration {
    /// SSH port Dokploy (and keel) use.
    pub port: u16,
    /// The user Dokploy connects as.
    pub username: String,
    /// Path of deployer's private key.
    pub deployer_key: String,
    /// SHA256 fingerprint of its public key.
    pub deployer_key_fingerprint: String,
    /// Dokploy SSH key: `<server>-deploy`.
    pub ssh_key_name: String,
    /// Whether that key was already in Dokploy when the plan was made.
    pub ssh_key_exists: bool,
}

pub struct PlanArgs<'a> {
    pub server: &'a str,
    pub ssh_key: &'a Path,
    pub ssh_user: &'a str,
    pub host: Option<&'a str>,
    pub swarm_advertise: Option<SwarmAdvertise>,
    pub deployer_key: Option<&'a Path>,
    pub server_user: &'a str,
    pub port: Option<u16>,
}

fn valid_user(flag: &str, user: &str) -> Result<()> {
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        bail!("{flag} {user:?} no es un usuario válido");
    }
    Ok(())
}

pub async fn plan_action(client: &DokployClient, args: PlanArgs<'_>) -> Result<PlannedAction> {
    let ssh_key = check_key_path("--ssh-key", args.ssh_key)?;
    let user = args.ssh_user.trim();
    valid_user("--ssh-user", user)?;
    if user == "root" {
        return Err(fail(
            Kind::Refused,
            "root no entra por SSH: usa un admin con sudo (opsadmin por defecto)",
        ));
    }
    let servers = client.get(ReadOperation::Servers, &[]).await?;
    let mut warnings = Vec::new();
    match decide_server(&servers, args.server, args.host)? {
        ServerChoice::Existing(server) => {
            if args.deployer_key.is_some() {
                warnings.push(format!(
                    "{} ya está en Dokploy: se ignora --deployer-key y no se toca su registro",
                    server.name
                ));
            }
            if args.port.is_some_and(|p| p != server.port) {
                warnings.push(format!(
                    "se ignora --port: se usa el puerto que Dokploy tiene ({})",
                    server.port
                ));
            }
            let script = fetch_script(client, &server.id).await?;
            Ok(PlannedAction::SetupServer {
                server_id: Some(server.id),
                server_name: server.name,
                host: server.ip,
                ssh_port: server.port,
                ssh_user: user.to_owned(),
                ssh_key: ssh_key.display().to_string(),
                script_sha256: Some(plan::content_sha256(&script)),
                script_lines: Some(script.lines().count()),
                docker_version: default_docker_version(&script),
                swarm_advertise: args.swarm_advertise,
                register: None,
                warnings,
            })
        }
        ServerChoice::Create { name, ip } => {
            let Some(deployer_key) = args.deployer_key else {
                return Err(fail(
                    Kind::MissingInput,
                    format!(
                        "{name} no está en Dokploy: para darlo de alta hace falta --deployer-key <llave privada de deployer>"
                    ),
                ));
            };
            let deployer_key = check_key_path("--deployer-key", deployer_key)?;
            let server_user = args.server_user.trim();
            valid_user("--server-user", server_user)?;
            let public = derive_public(&deployer_key)?;
            let key_name = ssh_key_name(&name);
            let keys = client.get_procedure("sshKey.all", &[]).await?;
            let existing_key = find_ssh_key(&keys, &key_name);
            if let Some((_, Some(remote))) = &existing_key {
                if !same_public_key(remote, &public) {
                    return Err(fail(
                        Kind::Refused,
                        format!(
                            "Dokploy ya tiene una llave {key_name} con otra pública: revísala en el panel o usa la llave de deployer que corresponde"
                        ),
                    ));
                }
            }
            let port = args.port.unwrap_or(22);
            Ok(PlannedAction::SetupServer {
                server_id: None,
                server_name: name,
                host: ip,
                ssh_port: port,
                ssh_user: user.to_owned(),
                ssh_key: ssh_key.display().to_string(),
                script_sha256: None,
                script_lines: None,
                docker_version: None,
                swarm_advertise: args.swarm_advertise,
                register: Some(ServerRegistration {
                    port,
                    username: server_user.to_owned(),
                    deployer_key: deployer_key.display().to_string(),
                    deployer_key_fingerprint: fingerprint(&public)?,
                    ssh_key_name: key_name,
                    ssh_key_exists: existing_key.is_some(),
                }),
                warnings,
            })
        }
    }
}

async fn fetch_script(client: &DokployClient, server_id: &str) -> Result<String> {
    let response = client
        .get_procedure("server.getDefaultCommand", &[("serverId", server_id)])
        .await?;
    script_from_response(&response)
}

/// A private key's absolute path.
fn check_key_path(flag: &str, path: &Path) -> Result<PathBuf> {
    if path.extension().is_some_and(|e| e == "pub") {
        bail!("{flag} debe ser la llave privada, no la .pub");
    }
    let path = fs::canonicalize(path)
        .with_context(|| format!("no se encontró la llave {}", path.display()))?;
    if !path.is_file() {
        bail!("{flag} {} no es un archivo", path.display());
    }
    Ok(path)
}

/// The public half of an unencrypted private key (`ssh-keygen -y`).
fn derive_public(private: &Path) -> Result<String> {
    let output = Command::new("ssh-keygen")
        .args(["-y", "-P", "", "-f"])
        .arg(private)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("no se pudo ejecutar ssh-keygen")?;
    let public = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || public.is_empty() {
        bail!(
            "ssh-keygen no pudo leer {}: la llave de deployer debe ser una privada sin passphrase (Dokploy la usa sin nadie que la escriba)",
            private.display()
        );
    }
    Ok(public)
}

/// The SHA256 fingerprint of a public key.
fn fingerprint(public: &str) -> Result<String> {
    let mut child = Command::new("ssh-keygen")
        .args(["-l", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("no se pudo ejecutar ssh-keygen")?;
    child
        .stdin
        .take()
        .context("ssh-keygen sin stdin")?
        .write_all(format!("{public}\n").as_bytes())?;
    let output = child.wait_with_output()?;
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .nth(1)
        .filter(|f| f.starts_with("SHA256:"))
        .map(str::to_owned)
        .context("ssh-keygen no dio la huella de la llave de deployer")
}

// ----------------------------------------------------------------- apply time

/// The deployer key, read at apply time to register the server.
struct DeployerKey {
    private: String,
    public: String,
}

/// Everything checked before the plan is claimed: a refusal here leaves it runnable.
pub struct Prepared {
    /// The reviewed script; `None` when the server is registered first.
    script: Option<String>,
    deployer: Option<DeployerKey>,
    conn: Connection,
    sudo_password: Option<String>,
    host_key: &'static str,
}

/// The `SetupServer` fields of a plan.
struct Spec<'a> {
    server_id: Option<&'a str>,
    server_name: &'a str,
    host: &'a str,
    port: u16,
    user: &'a str,
    key: &'a str,
    script_sha256: Option<&'a str>,
    swarm: Option<SwarmAdvertise>,
    register: Option<&'a ServerRegistration>,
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
            register,
            ..
        } => Ok(Spec {
            server_id: server_id.as_deref(),
            server_name,
            host,
            port: *ssh_port,
            user: ssh_user,
            key: ssh_key,
            script_sha256: script_sha256.as_deref(),
            swarm: *swarm_advertise,
            register: register.as_ref(),
        }),
        _ => bail!("el plan no es un setup-server"),
    }
}

pub async fn prepare(client: &DokployClient, plan: &Plan) -> Result<Prepared> {
    let spec = spec(plan)?;
    if !Path::new(spec.key).is_file() {
        bail!("no se encontró la llave {}", spec.key);
    }
    let (script, deployer) = match (spec.register, spec.server_id, spec.script_sha256) {
        (None, Some(server_id), Some(sha)) => {
            let script = fetch_script(client, server_id).await?;
            ensure_same_script(sha, &script)?;
            (Some(script), None)
        }
        (Some(register), None, None) => {
            let servers = client.get(ReadOperation::Servers, &[]).await?;
            if let ServerChoice::Existing(server) =
                decide_server(&servers, spec.server_name, Some(spec.host))?
            {
                return Err(fail(
                    Kind::Drift,
                    format!(
                        "{} ya está en Dokploy ({}) desde que se creó el plan; crea un plan nuevo",
                        server.name, server.id
                    ),
                ));
            }
            let path = Path::new(&register.deployer_key);
            let public = derive_public(path)?;
            if fingerprint(&public)? != register.deployer_key_fingerprint {
                return Err(fail(
                    Kind::Drift,
                    format!(
                        "la llave de deployer {} cambió desde que se creó el plan; crea un plan nuevo",
                        register.deployer_key
                    ),
                ));
            }
            let private = fs::read_to_string(path)
                .with_context(|| format!("no se pudo leer {}", register.deployer_key))?;
            (None, Some(DeployerKey { private, public }))
        }
        _ => bail!("plan de setup-server inconsistente"),
    };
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
        deployer,
        conn,
        sudo_password,
        host_key,
    })
}

/// `sshKey.create` (unless the key is there) and `server.create`; the new server's id.
async fn register_server(
    client: &DokployClient,
    name: &str,
    ip: &str,
    register: &ServerRegistration,
    deployer: &DeployerKey,
) -> Result<(String, Value)> {
    let keys = client.get_procedure("sshKey.all", &[]).await?;
    let (key_id, key_state) = match find_ssh_key(&keys, &register.ssh_key_name) {
        Some((id, public)) => {
            if public.is_some_and(|p| !same_public_key(&p, &deployer.public)) {
                return Err(fail(
                    Kind::Drift,
                    format!(
                        "apareció en Dokploy una llave {} con otra pública; revísala en el panel",
                        register.ssh_key_name
                    ),
                ));
            }
            (id, "reused")
        }
        None => {
            let organizations = client.get_procedure("organization.all", &[]).await?;
            let organization = organizations
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|o| {
                    o.get("id")
                        .or_else(|| o.get("organizationId"))
                        .and_then(Value::as_str)
                })
                .context("Dokploy no dio la organización de la API key")?
                .to_owned();
            client
                .post_procedure(
                    "sshKey.create",
                    json!({
                        "name": register.ssh_key_name,
                        "description": format!("keel setup-server · llave de {}", register.username),
                        "privateKey": deployer.private, "publicKey": deployer.public,
                        "organizationId": organization,
                    }),
                )
                .await
                .context("falló sshKey.create")?;
            let keys = client.get_procedure("sshKey.all", &[]).await?;
            let (id, _) = find_ssh_key(&keys, &register.ssh_key_name)
                .context("sshKey.create respondió pero la llave no aparece en sshKey.all")?;
            (id, "created")
        }
    };
    client
        .post_procedure(
            "server.create",
            json!({
                "name": name, "description": format!("keel setup-server · {name}"),
                "ipAddress": ip, "port": register.port, "username": register.username,
                "sshKeyId": key_id, "serverType": "deploy",
            }),
        )
        .await
        .context("falló server.create")?;
    let servers = client.get(ReadOperation::Servers, &[]).await?;
    let id = servers
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s.get("ipAddress").and_then(Value::as_str) == Some(ip))
        .and_then(|s| s.get("serverId").and_then(Value::as_str))
        .context("server.create respondió pero el server no aparece en server.all")?
        .to_owned();
    Ok((
        id.clone(),
        json!({"created": true, "server_id": id, "ssh_key": register.ssh_key_name, "ssh_key_state": key_state}),
    ))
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
        deployer,
        conn,
        sudo_password,
        host_key,
    } = prepared;
    let mut done = Map::new();
    done.insert("host_key".into(), json!(host_key));

    // Register the server, then ask for its script.
    let (server_id, script) = match (spec.register, deployer, script) {
        (Some(register), Some(deployer), None) => {
            progress("alta del server en Dokploy");
            let (id, registered) =
                match register_server(client, spec.server_name, spec.host, register, &deployer)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        return Err(fail_with(
                            Kind::Error,
                            format!(
                                "setup-server de {} se detuvo en el alta en Dokploy: {error}",
                                spec.server_name
                            ),
                            json!({"done": done}),
                        ));
                    }
                };
            drop(deployer);
            done.insert("dokploy_server".into(), registered);
            let script = match fetch_script(client, &id).await {
                Ok(script) => script,
                Err(error) => {
                    return Err(fail_with(
                        Kind::Error,
                        format!(
                            "el server {} quedó dado de alta ({id}) pero falló pedir su script: {error}",
                            spec.server_name
                        ),
                        json!({"done": done}),
                    ));
                }
            };
            done.insert("script_sha256".into(), json!(plan::content_sha256(&script)));
            (id, script)
        }
        (None, None, Some(script)) => (
            spec.server_id
                .context("plan de setup-server sin server_id")?
                .to_owned(),
            script,
        ),
        _ => bail!("plan de setup-server inconsistente"),
    };
    if spec.register.is_none() {
        done.insert("dokploy_server".into(), json!({"created": false}));
    }

    let root = Root {
        conn: &conn,
        password: sudo_password.as_deref(),
        redactor: Redactor::new(sudo_password.clone()),
    };
    let copy = save_script_copy(state, &server_id, &script)?;
    done.insert("script_copy".into(), json!(copy));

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

        // Swarm goes first: Dokploy's script inits its own on the public IP
        // unless the node is already part of one.
        let mut swarm_after_script = false;
        if spec.swarm == Some(SwarmAdvertise::Tailscale) {
            progress("Docker (si falta, como lo instalaría el script de Dokploy)");
            let out = root
                .run(&docker_install_script(&script), true)
                .context("falló instalar Docker antes del script de Dokploy; no se corrió Swarm ni el script")?;
            done.insert("docker".into(), docker_result(&out));

            progress("Swarm anunciado en la IP de Tailscale (antes del script de Dokploy)");
            let out = root
                .run(SWARM_TAILSCALE, false)
                .context("falló asegurar Swarm en la IP de Tailscale")?;
            let result = swarm_result(&out);
            swarm_after_script = result["state"] == "no_docker";
            done.insert("swarm".into(), result);
        }

        progress("script de Setup Server de Dokploy (unos minutos)");
        root.run(&script, true)
            .context("falló el script de Setup Server de Dokploy")?;
        done.insert("setup_script".into(), json!("ok"));

        root.run(&format!("usermod -aG docker {DEPLOY_USER}\n"), false)
            .with_context(|| format!("falló agregar {DEPLOY_USER} al grupo docker"))?;
        done.insert("docker_group".into(), json!("ok"));

        progress("/etc/dokploy con escritura para dokploy-mgmt");
        root.run(DOKPLOY_TREE_GROUP, false)
            .context("falló dar escritura a dokploy-mgmt en /etc/dokploy")?;
        done.insert("dokploy_tree".into(), json!("ok"));

        if swarm_after_script {
            // Docker came with Dokploy's script, so Swarm could not go first.
            progress("Swarm anunciado en la IP de Tailscale (Docker llegó con el script)");
            let out = root
                .run(SWARM_TAILSCALE, false)
                .context("falló asegurar Swarm en la IP de Tailscale")?;
            let mut result = swarm_result(&out);
            result["checked"] = json!("after_setup_script");
            done.insert("swarm".into(), result);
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
        .get_procedure("server.validate", &[("serverId", server_id.as_str())])
        .await
        .context("el setup terminó pero falló server.validate")?;
    let (checks, failed) = validation_checks(&response);
    let mut output = json!({
        "ok": failed.is_empty(), "plan_id": plan.id, "operation": plan.action.operation_name(),
        "server": spec.server_name, "server_id": server_id, "steps": done,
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
if ! command -v docker >/dev/null 2>&1; then echo "KEEL_SWARM no_docker - $ip"; exit 0; fi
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
    if state == "no_docker" {
        result["warning"] = json!(
            "Docker todavía no estaba: Swarm no pudo ir antes del script de Dokploy y se revisa después; si el script lo inicializó en otra IP, keel solo avisa"
        );
    }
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
                server_id: Some("7jfrQkT_2tufPr9wV8qgc".into()),
                server_name: "dev2".into(),
                host: "203.0.113.7".into(),
                ssh_port: 22,
                ssh_user: "opsadmin".into(),
                ssh_key: "/home/me/.ssh/dev2".into(),
                script_sha256: Some(plan::content_sha256("docker")),
                script_lines: Some(1),
                docker_version: None,
                swarm_advertise: Some(SwarmAdvertise::Tailscale),
                register: None,
                warnings: Vec::new(),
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
    fn decide_creates_only_unknown_servers_with_a_host() {
        assert!(matches!(
            decide_server(&servers(), "dev2", None).unwrap(),
            ServerChoice::Existing(ServerInfo { ref id, .. }) if id == "7jfrQkT_2tufPr9wV8qgc"
        ));
        assert_eq!(
            decide_server(&servers(), "dev3", Some("100.64.0.9")).unwrap(),
            ServerChoice::Create {
                name: "dev3".into(),
                ip: "100.64.0.9".into()
            }
        );
        // --host is required to create one.
        let error = decide_server(&servers(), "dev3", None).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::failure::Failure>()
                .unwrap()
                .kind,
            Kind::MissingInput
        );
        // An IP Dokploy already has is not registered twice.
        let error = decide_server(&servers(), "dev3", Some("203.0.113.7")).unwrap_err();
        assert!(error.to_string().contains("dev2"));
        // Ambiguity and wrong --host on an existing one still fail.
        assert!(decide_server(&servers(), "twin", Some("100.64.0.9")).is_err());
        assert!(decide_server(&servers(), "dev2", Some("100.64.0.9")).is_err());
        assert!(decide_server(&servers(), "bad name!", Some("100.64.0.9")).is_err());
    }

    #[test]
    fn ssh_keys_are_found_by_name_and_compared_without_comment() {
        let keys = json!([
            {"sshKeyId": "k1", "name": "dev3-deploy", "publicKey": "ssh-ed25519 AAAA deployer@dev3"},
            {"sshKeyId": "k2", "name": "other"}
        ]);
        assert_eq!(ssh_key_name("dev3"), "dev3-deploy");
        let (id, public) = find_ssh_key(&keys, "dev3-deploy").unwrap();
        assert_eq!(id, "k1");
        assert!(same_public_key(
            &public.unwrap(),
            "ssh-ed25519 AAAA me@laptop"
        ));
        assert!(!same_public_key("ssh-ed25519 AAAA", "ssh-ed25519 BBBB"));
        assert!(find_ssh_key(&keys, "nope").is_none());
    }

    #[test]
    fn a_registering_plan_keeps_only_the_deployer_fingerprint() {
        let plan = Plan::new(
            "org".into(),
            "prod".into(),
            PlannedAction::SetupServer {
                server_id: None,
                server_name: "dev3".into(),
                host: "100.64.0.9".into(),
                ssh_port: 22,
                ssh_user: "opsadmin".into(),
                ssh_key: "/home/me/.ssh/dev3".into(),
                script_sha256: None,
                script_lines: None,
                docker_version: None,
                swarm_advertise: None,
                register: Some(ServerRegistration {
                    port: 22,
                    username: "deployer".into(),
                    deployer_key: "/home/me/.ssh/dev3-deployer".into(),
                    deployer_key_fingerprint: "SHA256:abc".into(),
                    ssh_key_name: "dev3-deploy".into(),
                    ssh_key_exists: false,
                }),
                warnings: Vec::new(),
            },
            300,
        )
        .unwrap();
        assert_eq!(
            plan.action.operation_name(),
            "server.create+server.setup (ssh)"
        );
        let stored = serde_json::to_string(&plan).unwrap();
        assert!(!stored.contains("PRIVATE KEY"));
        assert!(!stored.to_lowercase().contains("privatekey"));
        let shown = plan.safe_output().to_string();
        assert!(shown.contains("SE DA DE ALTA"));
        assert!(shown.contains("SHA256:abc"));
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
        assert_eq!(
            swarm_result("KEEL_SWARM no_docker - 100.64.0.5")["state"],
            "no_docker"
        );
        assert!(SWARM_TAILSCALE.find("command -v docker") < SWARM_TAILSCALE.find("docker info"));
    }

    #[test]
    fn swarm_goes_before_dokploys_script() {
        let order = steps(Some(SwarmAdvertise::Tailscale), None, Some("28.5.0"));
        let at = |needle: &str| order.iter().position(|s| s.contains(needle)).unwrap();
        assert!(at("get.docker.com") < at("docker swarm init"));
        assert!(order[at("get.docker.com")].contains("28.5.0"));
        assert!(at("docker swarm init") < at("script de Setup Server"));
        assert!(at("dokploy-mgmt") < at("docker swarm init"));
        assert!(at("script de Setup Server") < at("server.validate"));
        assert!(at("script de Setup Server") < at("acme.json"));
        assert!(at("acme.json") < at("server.validate"));
        let without = steps(None, None, Some("28.5.0"));
        assert!(!without.iter().any(|s| s.contains("swarm")));
        assert!(!without.iter().any(|s| s.contains("get.docker.com")));
    }

    #[test]
    fn dokploy_tree_is_group_writable_but_acme_json_stays_600() {
        let s = DOKPLOY_TREE_GROUP;
        assert!(s.contains("chgrp -R dokploy-mgmt /etc/dokploy"));
        assert!(s.contains("-type d -exec chmod g+rwxs"));
        assert!(s.contains("! -name acme.json -exec chmod g+rw"));
        assert!(s.contains("-name acme.json -exec chmod 600"));
        assert!(!s.contains("chmod -R"));
    }

    const DOKPLOY_SCRIPT: &str = "\nset -e;\nDOCKER_VERSION=28.5.0\nOS_TYPE=$(grep -w \"ID\" /etc/os-release | cut -d \"=\" -f 2 | tr -d '\"')\nif [ \"$OS_TYPE\" = \"pop\" ]; then\n\tOS_TYPE=\"ubuntu\"\nfi\nOS_VERSION=$(grep -w \"VERSION_ID\" /etc/os-release | cut -d \"=\" -f 2 | tr -d '\"')\nif [ \"$OS_TYPE\" = \"ubuntu\" ] && [ \"$OS_VERSION\" = \"26.04\" ]; then\n\tDOCKER_VERSION=29.4.2\nfi\ncase \"$OS_TYPE\" in\narch | ubuntu) ;;\nesac\ncurl -s https://get.docker.com | $SUDO_CMD sh -s -- --version $DOCKER_VERSION 2>&1\ndocker swarm init --advertise-addr $advertise_addr\n";

    #[test]
    fn docker_version_comes_from_dokploys_script() {
        assert_eq!(
            default_docker_version(DOKPLOY_SCRIPT).as_deref(),
            Some("28.5.0")
        );
        assert_eq!(default_docker_version("echo hi"), None);
        assert_eq!(default_docker_version("DOCKER_VERSION=$(rm -rf /)"), None);
        let preamble = docker_preamble(DOKPLOY_SCRIPT).unwrap();
        // The per-OS repin comes along; the rest of the script does not.
        assert!(preamble.contains("DOCKER_VERSION=29.4.2"));
        assert!(preamble.contains("OS_TYPE=\"ubuntu\""));
        assert!(!preamble.contains("case"));
        assert!(!preamble.contains("swarm"));
        assert!(docker_preamble("DOCKER_VERSION=1\necho no case").is_err());
    }

    /// The generated script parses (`bash -n`, nothing runs). Set
    /// KEEL_TEST_DOKPLOY_SCRIPT to a real Dokploy script to check that one too.
    #[cfg(unix)]
    #[test]
    fn docker_install_script_is_valid_bash() {
        let mut scripts = vec![DOKPLOY_SCRIPT.to_owned()];
        if let Ok(path) = std::env::var("KEEL_TEST_DOKPLOY_SCRIPT") {
            let real = fs::read_to_string(path).unwrap();
            assert!(docker_preamble(&real).is_ok());
            scripts.push(real);
        }
        for script in scripts {
            let mut bash = Command::new("bash")
                .arg("-n")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            bash.stdin
                .take()
                .unwrap()
                .write_all(docker_install_script(&script).as_bytes())
                .unwrap();
            assert!(bash.wait().unwrap().success());
        }
    }

    #[test]
    fn docker_is_installed_like_dokploy_would_or_not_at_all() {
        let install = docker_install_script(DOKPLOY_SCRIPT);
        let at = |needle: &str| install.find(needle).unwrap();
        assert!(at("DOCKER_VERSION=29.4.2") < at("ubuntu | debian) ;;"));
        assert!(at("ubuntu | debian) ;;") < at("KEEL_DOCKER skipped"));
        assert!(at("KEEL_DOCKER present") < at("get.docker.com"));
        assert!(
            install.contains(
                "curl -s https://get.docker.com | sh -s -- --version \"$DOCKER_VERSION\""
            )
        );
        assert!(!install.contains("swarm"));
        // Without the version it only passes when Docker is already there.
        let fallback = docker_install_script("echo no version");
        assert!(fallback.contains("exit 1") && !fallback.contains("get.docker.com"));
        assert_eq!(
            docker_result("KEEL_DOCKER installed ubuntu 29.4.2\n")["version"],
            "29.4.2"
        );
        assert!(
            docker_result("KEEL_DOCKER skipped rocky 28.5.0")
                .get("warning")
                .is_some()
        );
    }
}
