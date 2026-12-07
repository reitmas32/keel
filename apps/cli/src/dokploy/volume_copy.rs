//! `plan volume-copy`: copies the contents of a Docker volume of one Dokploy
//! Compose into a volume of another, even on another server, through the
//! Dokploy API only (no SSH).
//!
//! The apply creates two temporary raw Composes, one next to each service
//! (same environment, same server): the source one serves the volume as a tar
//! stream, encrypted with a key made at apply time, to exactly one connection
//! on `<source-address>:<port>`; the destination one, on an empty volume,
//! connects, decrypts and extracts it. Both print machine-readable lines
//! (`KEEL_VOLCOPY …`) that keel reads with `compose.readLogs`, then compares
//! the file count and bytes of both sides. Both temporary Composes are always
//! stopped at the end and their env (the key) is emptied; deleting them is
//! left to a person in the panel.
//!
//! The key only lives in memory and in the env of the temporary Composes: it
//! is never in the plan, the output, the audit log or the Compose files.

use crate::dokploy::{
    client::{DokployClient, ReadOperation, ServiceAction, ServiceKind, WriteEndpoint},
    commands::{app_containers, resolve_detail},
    inventory::Service,
    logs::{Container, Redactor},
    plan::{Plan, PlannedAction},
};
use crate::failure::{Kind, fail, fail_with};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 39871;
pub const DEFAULT_TIMEOUT_MINUTES: u32 = 60;
pub const IMAGE: &str = "alpine:3.20";
/// The variable the temporary Composes read the key from.
pub const KEY_VAR: &str = "KEEL_VOLCOPY_KEY";
/// Prefix of the lines the temporary containers print for keel.
pub const MARK: &str = "KEEL_VOLCOPY";
/// How long the destination keeps retrying to connect to the source.
pub const CONNECT_RETRY_SECONDS: u32 = 300;
const POLL_EVERY: Duration = Duration::from_secs(5);
const LOG_TAIL: &str = "300";
/// Consecutive failed reads of the temporary Composes before giving up.
const MAX_READ_ERRORS: u32 = 6;
const PANEL_HOST: &str = "panel (host de Dokploy)";

/// One side of the copy, as resolved at plan time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeEnd {
    /// `proyecto/entorno/nombre` of the service.
    pub service: String,
    pub compose_id: String,
    pub environment_id: String,
    /// `None`: the panel host.
    pub server_id: Option<String>,
    pub server: String,
    pub app_name: String,
    /// The key in the Compose's top-level `volumes:`.
    pub volume: String,
    /// The real Docker volume name.
    pub docker_volume: String,
    /// Name of the temporary Compose keel creates next to this service.
    pub temporary_compose: String,
}

// ---------------------------------------------------------------- pure parts

/// The Docker volume behind `key` in a Compose file: `name:` when set (also
/// the legacy `external: {name: …}`), the key itself for an external volume
/// without a name, else `<appName>_<key>` as Docker Compose names it.
pub fn docker_volume_name(compose: &str, app_name: &str, key: &str, label: &str) -> Result<String> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(compose)
        .with_context(|| format!("el Compose de {label} no es YAML válido"))?;
    let volumes = yaml.get("volumes").and_then(serde_yaml::Value::as_mapping);
    let candidates: Vec<String> = volumes
        .into_iter()
        .flat_map(|m| m.keys())
        .filter_map(|k| k.as_str().map(str::to_owned))
        .collect();
    let Some(entry) = volumes.and_then(|m| m.get(key)) else {
        return Err(fail_with(
            Kind::ServiceNotFound,
            format!(
                "el Compose de {label} no declara el volumen {key:?} en su `volumes:` de primer nivel"
            ),
            json!({"candidates": candidates}),
        ));
    };
    let text = |value: Option<&serde_yaml::Value>| {
        value
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let external = entry.get("external");
    let is_external = match external {
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(serde_yaml::Value::Mapping(_)) => true,
        _ => false,
    };
    let name = text(entry.get("name"))
        .or_else(|| text(external.and_then(|e| e.get("name"))))
        .unwrap_or_else(|| {
            if is_external {
                key.to_owned()
            } else {
                format!("{app_name}_{key}")
            }
        });
    if name.contains('$') {
        return Err(fail(
            Kind::Refused,
            format!(
                "el volumen {key:?} de {label} toma su nombre de una variable ({name}); keel no puede saber el nombre real"
            ),
        ));
    }
    validate_docker_volume(&name)?;
    Ok(name)
}

/// Docker's rule for volume names.
pub fn validate_docker_volume(name: &str) -> Result<()> {
    let valid = name.len() >= 2
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    if !valid {
        bail!("{name:?} no es un nombre de volumen de Docker válido");
    }
    Ok(())
}

/// `--source-address`: an IP the destination server reaches, never one that
/// means "everywhere" or "this container". Returns a warning for an address
/// that is not private (RFC 1918, CGNAT/Tailscale, IPv6 ULA).
pub fn check_source_address(text: &str) -> Result<(IpAddr, Option<String>)> {
    let ip: IpAddr = text.trim().parse().map_err(|_| {
        fail(
            Kind::Refused,
            format!("--source-address {text:?} no es una IP (p. ej. la IP de Tailscale del server origen)"),
        )
    })?;
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return Err(fail(
            Kind::Refused,
            format!(
                "--source-address {ip} no sirve: debe ser una IP del server origen que el server destino alcance (p. ej. su IP de Tailscale)"
            ),
        ));
    }
    let private = match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private() || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    };
    let warning = (!private).then(|| {
        format!(
            "--source-address {ip} no es una IP privada ni de Tailscale: los datos van cifrados, pero el puerto queda expuesto en esa IP mientras dura la copia"
        )
    });
    Ok((ip, warning))
}

fn published_port(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(_) => format!("{ip}:{port}:{port}"),
        IpAddr::V6(_) => format!("[{ip}]:{port}:{port}"),
    }
}

fn socat_target(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(_) => format!("TCP:{ip}:{port}"),
        IpAddr::V6(_) => format!("TCP:[{ip}]:{port}"),
    }
}

/// Shell shared by both containers: `fail` prints an error line and keeps the
/// container alive so its log can still be read; `stats` counts the tree the
/// same way on both sides (busybox find/stat/awk).
const COMMON: &str = r#"set -u
fail() { echo "KEEL_VOLCOPY error $*"; exec sleep 86400; }
stats() {
  f=$(( $(find /v -type f | wc -l) ))
  d=$(( $(find /v -type d | wc -l) ))
  l=$(( $(find /v -type l | wc -l) ))
  b=$(find /v -type f -exec stat -c %s {} + | awk '{s+=$1} END {printf "%.0f", s}')
  echo "KEEL_VOLCOPY stats files=$f dirs=$d links=$l bytes=${b:-0}"
}
[ -n "${KEEL_VOLCOPY_KEY:-}" ] || fail "falta KEEL_VOLCOPY_KEY en el env del Compose"
apk add --no-cache tar openssl socat >/tmp/apk.log 2>&1 || { tail -n 5 /tmp/apk.log; fail "apk add tar openssl socat falló"; }
set -o pipefail
"#;

/// The source container's script: stats, then one encrypted tar stream to the
/// first connection, then sleep.
pub fn source_script(port: u16) -> String {
    format!(
        "{COMMON}stats\n\
         echo \"KEEL_VOLCOPY listening port={port}\"\n\
         if tar -C /v --numeric-owner -cpf - . | openssl enc -aes-256-ctr -pbkdf2 -pass env:KEEL_VOLCOPY_KEY | socat -u - TCP-LISTEN:{port},reuseaddr; then\n\
         \x20 echo \"KEEL_VOLCOPY done\"\n\
         else\n\
         \x20 fail \"falló el envío (tar | openssl | socat)\"\n\
         fi\n\
         exec sleep 86400\n"
    )
}

/// The destination container's script: refuse a non-empty volume, receive
/// with retries while nothing was written, stats, then sleep.
pub fn destination_script(ip: IpAddr, port: u16) -> String {
    let target = socat_target(ip, port);
    format!(
        "{COMMON}[ -z \"$(ls -A /v)\" ] || fail \"el volumen destino no está vacío; keel no sobrescribe datos\"\n\
         end=$(( $(date +%s) + {CONNECT_RETRY_SECONDS} ))\n\
         n=0\n\
         until {{ socat -u {target},connect-timeout=10 -; echo $? > /tmp/socat.status; }} | openssl enc -d -aes-256-ctr -pbkdf2 -pass env:KEEL_VOLCOPY_KEY | tar -C /v --numeric-owner -xpf -; do\n\
         \x20 [ -z \"$(ls -A /v)\" ] || fail \"la transferencia se cortó a medias; el volumen destino quedó con datos parciales\"\n\
         \x20 [ \"$(cat /tmp/socat.status)\" != 0 ] || fail \"se recibió el flujo completo pero no se pudo descifrar ni extraer (¿llave distinta o datos corruptos?)\"\n\
         \x20 [ \"$(date +%s)\" -lt \"$end\" ] || fail \"no se pudo recibir de {ip}:{port} en {CONNECT_RETRY_SECONDS} s\"\n\
         \x20 n=$((n+1)); echo \"KEEL_VOLCOPY retry $n\"\n\
         \x20 sleep 5\n\
         done\n\
         stats\n\
         echo \"KEEL_VOLCOPY done\"\n\
         exec sleep 86400\n"
    )
}

/// Docker Compose interpolates `$` in the whole file: the script needs `$$`.
fn compose_escape(script: &str) -> String {
    script.replace('$', "$$")
}

fn service_yaml(script: &str, volume_entry: Value, ports: Option<String>) -> Value {
    let mut service = json!({
        "image": IMAGE,
        "restart": "no",
        "init": true,
        "command": ["/bin/sh", "-c", compose_escape(script)],
        "environment": { KEY_VAR: format!("${{{KEY_VAR}}}") },
        "volumes": [volume_entry],
        "labels": {"tech.keel.volume-copy": "temporary"},
    });
    if let Some(ports) = ports {
        service["ports"] = json!([ports]);
    }
    service
}

fn to_yaml(value: &Value) -> Result<String> {
    // serde_yaml writes YAML 1.2, where a bare `no` is a string; a YAML 1.1
    // reader would take it as false.
    Ok(serde_yaml::to_string(value)?.replace("\n    restart: no\n", "\n    restart: \"no\"\n"))
}

/// The source Compose: the existing volume, external and read-only, and the
/// port published only on `ip`.
pub fn source_compose(docker_volume: &str, ip: IpAddr, port: u16) -> Result<String> {
    validate_docker_volume(docker_volume)?;
    let mount = json!({"type": "volume", "source": "data", "target": "/v", "read_only": true});
    to_yaml(&json!({
        "services": {"copy": service_yaml(&source_script(port), mount, Some(published_port(ip, port)))},
        "volumes": {"data": {"external": true, "name": docker_volume}},
    }))
}

/// The destination Compose: the volume by its real name, not external, so
/// Docker creates it when it does not exist yet.
pub fn destination_compose(docker_volume: &str, ip: IpAddr, port: u16) -> Result<String> {
    validate_docker_volume(docker_volume)?;
    let mount = json!({"type": "volume", "source": "data", "target": "/v"});
    to_yaml(&json!({
        "services": {"copy": service_yaml(&destination_script(ip, port), mount, None)},
        "volumes": {"data": {"name": docker_volume}},
    }))
}

/// A random 32-byte key as hex, from three v4 UUIDs (the OS's secure RNG).
pub fn generate_key() -> String {
    let mut hasher = Sha256::new();
    for _ in 0..3 {
        hasher.update(uuid::Uuid::new_v4().as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// What a tree holds, as both containers count it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
}

/// `files=1 dirs=2 links=0 bytes=3` (after `KEEL_VOLCOPY stats `).
pub fn parse_stats(text: &str) -> Option<Stats> {
    let mut stats = Stats {
        files: 0,
        dirs: 0,
        links: 0,
        bytes: 0,
    };
    let mut seen = 0;
    for pair in text.split_whitespace() {
        let (key, value) = pair.split_once('=')?;
        let value: u64 = value.parse().ok()?;
        match key {
            "files" => stats.files = value,
            "dirs" => stats.dirs = value,
            "links" => stats.links = value,
            "bytes" => stats.bytes = value,
            _ => continue,
        }
        seen += 1;
    }
    (seen == 4).then_some(stats)
}

/// The fields in which two trees differ (empty: they match).
pub fn stats_mismatch(source: &Stats, destination: &Stats) -> Vec<String> {
    [
        ("files", source.files, destination.files),
        ("dirs", source.dirs, destination.dirs),
        ("links", source.links, destination.links),
        ("bytes", source.bytes, destination.bytes),
    ]
    .into_iter()
    .filter(|(_, a, b)| a != b)
    .map(|(name, a, b)| format!("{name}: origen {a}, destino {b}"))
    .collect()
}

/// What a temporary container has said so far.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub stats: Option<Stats>,
    pub listening: bool,
    pub retries: u32,
    pub done: bool,
    pub error: Option<String>,
}

impl Progress {
    fn finished(&self) -> bool {
        self.done || self.error.is_some()
    }
    fn describe(&self) -> String {
        if let Some(error) = &self.error {
            return format!("error: {error}");
        }
        if self.done {
            return "terminó".into();
        }
        if self.listening {
            return "esperando la conexión del destino".into();
        }
        if self.retries > 0 {
            return format!("conectando (reintento {})", self.retries);
        }
        "preparando".into()
    }
}

/// Reads the `KEEL_VOLCOPY …` lines of a container's (redacted) log.
pub fn progress<'a>(lines: impl IntoIterator<Item = &'a str>) -> Progress {
    let mut progress = Progress::default();
    for line in lines {
        let Some(rest) = line
            .trim()
            .strip_prefix(MARK)
            .and_then(|r| r.strip_prefix(' '))
        else {
            continue;
        };
        let (word, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        match word {
            "stats" => progress.stats = parse_stats(tail).or(progress.stats),
            "listening" => progress.listening = true,
            "retry" => progress.retries = tail.trim().parse().unwrap_or(progress.retries + 1),
            "done" => progress.done = true,
            "error" => progress.error = Some(tail.trim().to_owned()),
            _ => {}
        }
    }
    progress
}

/// What the apply does, in order, for the plan summary.
pub fn steps() -> Vec<String> {
    vec![
        "generar una llave aleatoria de 32 bytes (solo en memoria; nunca en el plan, la salida ni el audit log)".into(),
        format!("compose.create + compose.update (sourceType raw, env {KEY_VAR}) de los dos Composes temporales, cada uno en el entorno y server de su servicio"),
        "compose.deploy del origen; esperar a que escuche".into(),
        "compose.deploy del destino; seguir ambos con compose.readLogs hasta `done` o `error`".into(),
        "comparar archivos, directorios, enlaces y bytes de ambos lados".into(),
        "siempre: compose.stop de los dos temporales y vaciar su env; borrarlos queda a una persona en el panel".into(),
    ]
}

// ------------------------------------------------------------------ plan time

pub struct PlanArgs<'a> {
    pub plan_id: uuid::Uuid,
    pub from: &'a str,
    pub from_volume: &'a str,
    pub to: &'a str,
    pub to_volume: &'a str,
    pub source_address: &'a str,
    pub port: u16,
    pub allow_running: bool,
    pub timeout_minutes: u32,
}

/// `volcopy-<first 8 of the plan id>-<role>`.
pub fn temporary_name(plan_id: uuid::Uuid, role: &str) -> String {
    format!("volcopy-{}-{role}", &plan_id.simple().to_string()[..8])
}

pub async fn plan_action(client: &DokployClient, args: PlanArgs<'_>) -> Result<PlannedAction> {
    let (ip, address_warning) = check_source_address(args.source_address)?;
    if args.port < 1024 {
        bail!("--port debe estar entre 1024 y 65535");
    }
    if !(1..=1440).contains(&args.timeout_minutes) {
        bail!("--timeout-minutes debe estar entre 1 y 1440");
    }
    let servers = client
        .get(ReadOperation::Servers, &[])
        .await
        .unwrap_or(Value::Null);
    let (from, from_detail) = resolve_detail(client, args.from).await?;
    let (to, to_detail) = resolve_detail(client, args.to).await?;
    let source = end_of(
        &from,
        &from_detail,
        args.from_volume,
        &servers,
        temporary_name(args.plan_id, "src"),
    )?;
    let destination = end_of(
        &to,
        &to_detail,
        args.to_volume,
        &servers,
        temporary_name(args.plan_id, "dst"),
    )?;
    if source.docker_volume == destination.docker_volume
        && source.server_id == destination.server_id
    {
        return Err(fail(
            Kind::Refused,
            format!(
                "origen y destino son el mismo volumen ({} en {})",
                source.docker_volume, source.server
            ),
        ));
    }
    let mut warnings: Vec<String> = address_warning.into_iter().collect();
    let running = |containers: &[Container]| -> Vec<String> {
        containers
            .iter()
            .filter(|c| c.state == "running")
            .map(|c| c.name.clone())
            .collect()
    };
    let source_running = running(&end_containers(client, &source, &from_detail).await?);
    if !source_running.is_empty() {
        if !args.allow_running {
            return Err(fail_with(
                Kind::Refused,
                format!(
                    "{} tiene contenedores corriendo: deténlo antes (`keel plan stop {}` → apply) para copiar datos consistentes, o usa --allow-running",
                    source.service, source.service
                ),
                json!({"running": source_running}),
            ));
        }
        warnings.push(format!(
            "{} sigue corriendo ({}): la copia puede quedar inconsistente y las cuentas no coincidir",
            source.service,
            source_running.join(", ")
        ));
    }
    let destination_running = running(&end_containers(client, &destination, &to_detail).await?);
    if !destination_running.is_empty() {
        warnings.push(format!(
            "{} tiene contenedores corriendo ({}): si ya usan el volumen destino, la copia se rechaza por no estar vacío; detenlo antes",
            destination.service,
            destination_running.join(", ")
        ));
    }
    // Make sure both files build before the plan is saved.
    source_compose(&source.docker_volume, ip, args.port)?;
    destination_compose(&destination.docker_volume, ip, args.port)?;
    Ok(PlannedAction::VolumeCopy {
        source: Box::new(source),
        destination: Box::new(destination),
        source_address: ip.to_string(),
        port: args.port,
        allow_running: args.allow_running,
        timeout_minutes: args.timeout_minutes,
        warnings,
    })
}

fn end_of(
    service: &Service,
    detail: &Value,
    volume: &str,
    servers: &Value,
    temporary_compose: String,
) -> Result<VolumeEnd> {
    let label = service.label();
    if service.kind != ServiceKind::Compose {
        return Err(fail(
            Kind::Refused,
            format!(
                "{label} es un {}: volume-copy solo copia volúmenes de un Compose",
                service.kind.label()
            ),
        ));
    }
    let text = |key: &str| {
        detail
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if detail.get("randomize").and_then(Value::as_bool) == Some(true) {
        return Err(fail(
            Kind::Refused,
            format!(
                "{label} tiene «randomize» activo: Dokploy cambia los nombres de sus volúmenes y keel no puede saber el real"
            ),
        ));
    }
    let app_name = text("appName").unwrap_or_else(|| service.app_name.clone());
    if app_name.is_empty() {
        bail!("Dokploy no trae el appName de {label}");
    }
    let Some(compose_file) = text("composeFile") else {
        return Err(fail(
            Kind::Refused,
            format!(
                "Dokploy no tiene el archivo del Compose {label} (¿su origen es git?): keel necesita leer su `volumes:`"
            ),
        ));
    };
    let environment_id =
        text("environmentId").with_context(|| format!("Dokploy no trae el entorno de {label}"))?;
    let server_id = text("serverId");
    let server = match &server_id {
        None => PANEL_HOST.to_owned(),
        Some(id) => servers
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s.get("serverId").and_then(Value::as_str) == Some(id))
            .and_then(|s| s.get("name").and_then(Value::as_str))
            .unwrap_or(id)
            .to_owned(),
    };
    let volume = volume.trim();
    if volume.is_empty() {
        bail!("el nombre del volumen no puede estar vacío");
    }
    let docker_volume = docker_volume_name(&compose_file, &app_name, volume, &label)?;
    Ok(VolumeEnd {
        service: label,
        compose_id: service.id.clone(),
        environment_id,
        server_id,
        server,
        app_name,
        volume: volume.to_owned(),
        docker_volume,
        temporary_compose,
    })
}

async fn end_containers(
    client: &DokployClient,
    end: &VolumeEnd,
    detail: &Value,
) -> Result<Vec<Container>> {
    let app_type = match detail.get("composeType").and_then(Value::as_str) {
        Some("stack") => "stack",
        _ => "docker-compose",
    };
    app_containers(client, &end.app_name, app_type, end.server_id.as_deref()).await
}

pub fn safe_summary(
    source: &VolumeEnd,
    destination: &VolumeEnd,
    source_address: &str,
    port: u16,
    allow_running: bool,
    timeout_minutes: u32,
    warnings: &[String],
) -> Value {
    let side = |end: &VolumeEnd| {
        json!({
            "service": end.service, "compose_id": end.compose_id, "server": end.server,
            "server_id": end.server_id, "volume": end.volume, "docker_volume": end.docker_volume,
            "temporary_compose": end.temporary_compose,
        })
    };
    let address = match source_address.parse::<IpAddr>() {
        Ok(IpAddr::V6(_)) => format!("[{source_address}]:{port}"),
        _ => format!("{source_address}:{port}"),
    };
    let mut summary = json!({
        "from": side(source), "to": side(destination),
        "source_address": address, "image": IMAGE,
        "allow_running": allow_running, "timeout_minutes": timeout_minutes,
        "temporary_composes": [source.temporary_compose, destination.temporary_compose],
        "steps": steps(),
        "note": "la llave de cifrado se genera al aplicar y solo vive en memoria y en el env de los Composes temporales (que se vacía al final); el destino debe estar vacío o no existir. Al desplegar después el servicio destino, Docker Compose avisa que el volumen lo creó otro proyecto: es solo un aviso"
    });
    if !warnings.is_empty() {
        summary["warnings"] = json!(warnings);
    }
    summary
}

// ----------------------------------------------------------------- apply time

struct Spec<'a> {
    source: &'a VolumeEnd,
    destination: &'a VolumeEnd,
    ip: IpAddr,
    port: u16,
    allow_running: bool,
    timeout: Duration,
}

fn spec(plan: &Plan) -> Result<Spec<'_>> {
    match &plan.action {
        PlannedAction::VolumeCopy {
            source,
            destination,
            source_address,
            port,
            allow_running,
            timeout_minutes,
            ..
        } => Ok(Spec {
            source,
            destination,
            ip: source_address
                .parse()
                .context("la IP de origen del plan no es válida")?,
            port: *port,
            allow_running: *allow_running,
            timeout: Duration::from_secs(u64::from(*timeout_minutes) * 60),
        }),
        _ => bail!("el plan no es un volume-copy"),
    }
}

/// Checks made before the plan is claimed (a refusal leaves it runnable): the
/// source must still be stopped, unless the plan allows it.
pub async fn prepare(client: &DokployClient, plan: &Plan) -> Result<()> {
    let spec = spec(plan)?;
    if spec.allow_running {
        return Ok(());
    }
    let detail = client
        .get(
            ReadOperation::Compose,
            &[("composeId", spec.source.compose_id.as_str())],
        )
        .await?;
    let running: Vec<String> = end_containers(client, spec.source, &detail)
        .await?
        .into_iter()
        .filter(|c| c.state == "running")
        .map(|c| c.name)
        .collect();
    if !running.is_empty() {
        return Err(fail_with(
            Kind::Drift,
            format!(
                "{} volvió a correr desde que se creó el plan; deténlo y aplica de nuevo",
                spec.source.service
            ),
            json!({"running": running}),
        ));
    }
    Ok(())
}

/// A temporary Compose keel created.
struct Temporary {
    role: &'static str,
    name: String,
    service: String,
    compose_id: String,
    app_name: String,
    server_id: Option<String>,
}

impl Temporary {
    fn view(&self) -> Value {
        json!({"role": self.role, "name": self.name, "service": self.service, "compose_id": self.compose_id})
    }
}

pub async fn execute(client: &DokployClient, plan: &Plan) -> Result<Value> {
    let spec = spec(plan)?;
    let key = generate_key();
    let redactor = Redactor::new([key.clone()]);
    let mut created: Vec<Temporary> = Vec::new();
    let mut seen = Map::new();
    let outcome = run(
        client,
        plan,
        &spec,
        &key,
        &redactor,
        &mut created,
        &mut seen,
    )
    .await;

    // Whatever happened: nothing keeps listening and the key leaves Dokploy.
    let mut cleanup = Vec::new();
    for temporary in &created {
        progress_line(&format!("deteniendo {}", temporary.name));
        let stopped = client
            .post(
                WriteEndpoint::Action(ServiceKind::Compose, ServiceAction::Stop),
                json!({"composeId": temporary.compose_id}),
            )
            .await;
        let cleared = client
            .post_procedure(
                "compose.update",
                json!({"composeId": temporary.compose_id, "env": ""}),
            )
            .await;
        let mut entry = json!({"name": temporary.name, "stopped": stopped.is_ok(), "env_cleared": cleared.is_ok()});
        if let Err(error) = &stopped {
            entry["stop_error"] = json!(redactor.redact(&error.to_string()));
        }
        if let Err(error) = &cleared {
            entry["env_error"] = json!(redactor.redact(&error.to_string()));
        }
        cleanup.push(entry);
    }
    let temporaries: Vec<Value> = created.iter().map(Temporary::view).collect();
    let delete_note = if created.is_empty() {
        "no se creó ningún Compose temporal".to_owned()
    } else {
        format!(
            "{} quedan detenidos y sin env; bórralos desde el panel de Dokploy cuando quieras",
            created
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(" y ")
        )
    };
    match outcome {
        Ok(verified) => Ok(json!({
            "ok": true, "plan_id": plan.id, "operation": plan.action.operation_name(),
            "from": {"service": spec.source.service, "docker_volume": spec.source.docker_volume, "server": spec.source.server},
            "to": {"service": spec.destination.service, "docker_volume": spec.destination.docker_volume, "server": spec.destination.server},
            "verified": verified,
            "temporary_composes": temporaries, "cleanup": cleanup,
            "next_step": format!("{delete_note}. Despliega {} cuando quieras usar los datos", spec.destination.service),
        })),
        Err(error) => {
            let message = redactor.redact(&format!("{error:#}"));
            Err(fail_with(
                Kind::Error,
                format!("volume-copy no terminó: {message}"),
                json!({
                    "progress": seen, "temporary_composes": temporaries, "cleanup": cleanup,
                    "note": format!("{delete_note}. El volumen destino queda como está para revisarlo; mira los logs de los temporales con `keel get logs <proyecto/entorno/volcopy-…>` antes de borrarlos"),
                }),
            ))
        }
    }
}

fn progress_line(step: &str) {
    eprintln!("» {step}");
}

async fn run(
    client: &DokployClient,
    plan: &Plan,
    spec: &Spec<'_>,
    key: &str,
    redactor: &Redactor,
    created: &mut Vec<Temporary>,
    seen: &mut Map<String, Value>,
) -> Result<Value> {
    let description = format!(
        "Temporal de keel volume-copy (plan {}): {}:{} → {}:{}. Ya se puede borrar.",
        plan.id,
        spec.source.service,
        spec.source.volume,
        spec.destination.service,
        spec.destination.volume
    );
    let source_file = source_compose(&spec.source.docker_volume, spec.ip, spec.port)?;
    let destination_file =
        destination_compose(&spec.destination.docker_volume, spec.ip, spec.port)?;
    let deadline = Instant::now() + spec.timeout;

    progress_line(&format!(
        "Compose temporal de origen {} en {}",
        spec.source.temporary_compose, spec.source.server
    ));
    create_temporary(
        client,
        spec.source,
        "source",
        &source_file,
        &description,
        key,
        created,
    )
    .await?;
    progress_line(&format!(
        "Compose temporal de destino {} en {}",
        spec.destination.temporary_compose, spec.destination.server
    ));
    create_temporary(
        client,
        spec.destination,
        "destination",
        &destination_file,
        &description,
        key,
        created,
    )
    .await?;

    progress_line(&format!("desplegando {}", created[0].name));
    deploy(client, &created[0]).await?;
    // The destination only starts once the source listens, so its connection
    // retries are not spent waiting for an image pull on the other server.
    let mut source = Progress::default();
    let mut errors = 0;
    let mut last = String::new();
    while !(source.listening || source.finished()) {
        match observe(client, &created[0], redactor).await {
            Ok(Some(p)) => {
                errors = 0;
                source = p;
            }
            Ok(None) => errors = 0,
            Err(error) => note_error(&mut errors, error)?,
        }
        report("origen", &source, &mut last);
        seen.insert("source".into(), json!(source));
        if let Some(error) = &source.error {
            bail!("el origen falló: {error}");
        }
        if source.listening || source.done {
            break;
        }
        wait(deadline, "a que el origen escuche").await?;
    }

    progress_line(&format!("desplegando {}", created[1].name));
    deploy(client, &created[1]).await?;
    let mut destination = Progress::default();
    let mut last_destination = String::new();
    loop {
        for (index, state, last) in [
            (0, &mut source, &mut last),
            (1, &mut destination, &mut last_destination),
        ] {
            if state.finished() {
                continue;
            }
            match observe(client, &created[index], redactor).await {
                Ok(Some(p)) => {
                    errors = 0;
                    *state = p;
                }
                Ok(None) => errors = 0,
                Err(error) => note_error(&mut errors, error)?,
            }
            report(if index == 0 { "origen" } else { "destino" }, state, last);
        }
        seen.insert("source".into(), json!(source));
        seen.insert("destination".into(), json!(destination));
        if let Some(error) = &destination.error {
            bail!("el destino falló: {error}");
        }
        if let Some(error) = &source.error {
            bail!("el origen falló: {error}");
        }
        if source.done && destination.done {
            break;
        }
        wait(deadline, "a que termine la copia").await?;
    }

    let (Some(from), Some(to)) = (source.stats, destination.stats) else {
        bail!("los contenedores terminaron sin reportar sus cuentas (KEEL_VOLCOPY stats)");
    };
    let mismatch = stats_mismatch(&from, &to);
    if !mismatch.is_empty() {
        bail!("la copia terminó pero no coincide: {}", mismatch.join("; "));
    }
    progress_line(&format!(
        "verificado: {} archivos, {} bytes",
        to.files, to.bytes
    ));
    Ok(json!({"match": true, "source": from, "destination": to}))
}

fn note_error(errors: &mut u32, error: anyhow::Error) -> Result<()> {
    *errors += 1;
    if *errors >= MAX_READ_ERRORS {
        return Err(
            error.context("falló leer el estado de los Composes temporales varias veces seguidas")
        );
    }
    eprintln!("  (no se pudo leer el estado, se reintenta: {error})");
    Ok(())
}

fn report(role: &str, progress: &Progress, last: &mut String) {
    let now = progress.describe();
    if *last != now {
        eprintln!("  {role}: {now}");
        *last = now;
    }
}

async fn wait(deadline: Instant, what: &str) -> Result<()> {
    if Instant::now() + POLL_EVERY > deadline {
        bail!("se acabó el tiempo (--timeout-minutes) esperando {what}");
    }
    tokio::time::sleep(POLL_EVERY).await;
    Ok(())
}

async fn create_temporary(
    client: &DokployClient,
    end: &VolumeEnd,
    role: &'static str,
    compose_file: &str,
    description: &str,
    key: &str,
    created: &mut Vec<Temporary>,
) -> Result<()> {
    let mut body = json!({
        "name": end.temporary_compose, "environmentId": end.environment_id,
        "composeType": "docker-compose", "composeFile": compose_file,
        "description": description,
    });
    if let Some(server) = &end.server_id {
        body["serverId"] = json!(server);
    }
    let response = client.post(WriteEndpoint::ComposeCreate, body).await?;
    let compose_id = response
        .get("composeId")
        .and_then(Value::as_str)
        .with_context(|| {
            format!(
                "compose.create de {} respondió sin composeId; revisa el panel",
                end.temporary_compose
            )
        })?
        .to_owned();
    let service = match end.service.rsplit_once('/') {
        Some((prefix, _)) => format!("{prefix}/{}", end.temporary_compose),
        None => end.temporary_compose.clone(),
    };
    created.push(Temporary {
        role,
        name: end.temporary_compose.clone(),
        service,
        compose_id: compose_id.clone(),
        app_name: response
            .get("appName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        server_id: end.server_id.clone(),
    });
    // Dokploy creates a Compose with a git source; the env goes in the same call.
    client
        .post_procedure(
            "compose.update",
            json!({"composeId": compose_id, "sourceType": "raw", "env": format!("{KEY_VAR}={key}")}),
        )
        .await
        .with_context(|| {
            format!(
                "el Compose {} se creó pero falló ponerle sourceType raw y su env",
                end.temporary_compose
            )
        })?;
    let temporary = created.last_mut().expect("just pushed");
    if temporary.app_name.is_empty() {
        let detail = client
            .get(
                ReadOperation::Compose,
                &[("composeId", compose_id.as_str())],
            )
            .await?;
        temporary.app_name = detail
            .get("appName")
            .and_then(Value::as_str)
            .context("Dokploy no trae el appName del Compose temporal")?
            .to_owned();
    }
    Ok(())
}

async fn deploy(client: &DokployClient, temporary: &Temporary) -> Result<()> {
    client
        .post(
            WriteEndpoint::Action(ServiceKind::Compose, ServiceAction::Deploy),
            json!({"composeId": temporary.compose_id}),
        )
        .await
        .with_context(|| format!("falló compose.deploy de {}", temporary.name))?;
    Ok(())
}

/// What a temporary Compose's container has printed, or `None` while it has
/// no container yet. A failed deploy is an error.
async fn observe(
    client: &DokployClient,
    temporary: &Temporary,
    redactor: &Redactor,
) -> Result<Option<Progress>> {
    let detail = client
        .get(
            ReadOperation::Compose,
            &[("composeId", temporary.compose_id.as_str())],
        )
        .await?;
    if detail.get("composeStatus").and_then(Value::as_str) == Some("error") {
        return Ok(Some(Progress {
            error: Some(format!(
                "el deploy de {} falló; mira `keel get deploy-log {}`",
                temporary.name, temporary.service
            )),
            ..Progress::default()
        }));
    }
    let containers = app_containers(
        client,
        &temporary.app_name,
        "docker-compose",
        temporary.server_id.as_deref(),
    )
    .await?;
    let Some(container) = containers
        .iter()
        .find(|c| c.state == "running")
        .or_else(|| containers.first())
    else {
        return Ok(None);
    };
    let text = client
        .get_procedure(
            "compose.readLogs",
            &[
                ("composeId", temporary.compose_id.as_str()),
                ("containerId", container.id.as_str()),
                ("tail", LOG_TAIL),
                ("since", "all"),
            ],
        )
        .await?;
    let text = text.as_str().unwrap_or_default();
    let lines = redactor.lines(text);
    let mut progress = progress(lines.iter().map(|l| l.line.as_str()));
    if !progress.finished() && container.state != "running" && !container.state.is_empty() {
        progress.error = Some(format!(
            "el contenedor de {} quedó en {} sin reportar fin",
            temporary.name, container.state
        ));
    }
    Ok(Some(progress))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOKI: &str = "services:\n  loki:\n    image: grafana/loki\n    volumes:\n      - loki-data:/loki\nvolumes:\n  loki-data: {}\n  named:\n    name: shared_named\n  ext:\n    external: true\n  legacy:\n    external:\n      name: old_style\n  bare:\n  var:\n    name: ${VOL}\n";

    #[test]
    fn docker_volume_names_follow_compose() {
        let name = |key| docker_volume_name(LOKI, "ops-loki-abc123", key, "ops/production/loki");
        assert_eq!(name("loki-data").unwrap(), "ops-loki-abc123_loki-data");
        assert_eq!(name("bare").unwrap(), "ops-loki-abc123_bare");
        assert_eq!(name("named").unwrap(), "shared_named");
        assert_eq!(name("ext").unwrap(), "ext");
        assert_eq!(name("legacy").unwrap(), "old_style");
        assert!(name("var").is_err());
    }

    #[test]
    fn a_missing_volume_key_lists_the_candidates() {
        let error = docker_volume_name(LOKI, "app", "data", "ops/production/loki").unwrap_err();
        let (report, code) = crate::failure::report(&error);
        assert_eq!(code, Kind::ServiceNotFound.exit_code());
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("\"data\"")
        );
        assert_eq!(report["error"]["details"]["candidates"][0], "loki-data");
        assert!(docker_volume_name("services: {}\n", "app", "data", "x").is_err());
        assert!(docker_volume_name("::: no yaml", "app", "data", "x").is_err());
    }

    #[test]
    fn source_addresses_must_be_reachable_ips() {
        assert!(check_source_address("100.82.86.47").unwrap().1.is_none());
        assert!(check_source_address("10.0.0.3").unwrap().1.is_none());
        assert!(
            check_source_address("fd7a:115c:a1e0::1")
                .unwrap()
                .1
                .is_none()
        );
        assert!(check_source_address("203.0.113.7").unwrap().1.is_some());
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "::",
            "::1",
            "ops",
            "100.82.86.47:39871",
        ] {
            assert!(check_source_address(bad).is_err(), "{bad}");
        }
    }

    fn parse(yaml: &str) -> serde_yaml::Value {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn source_compose_binds_one_ip_and_mounts_read_only() {
        let ip: IpAddr = "100.82.86.47".parse().unwrap();
        let file = source_compose("ops-loki-abc123_loki-data", ip, 39871).unwrap();
        let yaml = parse(&file);
        let copy = &yaml["services"]["copy"];
        assert_eq!(copy["image"].as_str(), Some(IMAGE));
        assert_eq!(copy["restart"].as_str(), Some("no"));
        assert!(file.contains("restart: \"no\"\n"));
        assert_eq!(copy["ports"][0].as_str(), Some("100.82.86.47:39871:39871"));
        assert_eq!(copy["volumes"][0]["read_only"].as_bool(), Some(true));
        assert_eq!(copy["volumes"][0]["target"].as_str(), Some("/v"));
        assert_eq!(
            copy["environment"][KEY_VAR].as_str(),
            Some("${KEEL_VOLCOPY_KEY}")
        );
        let volume = &yaml["volumes"]["data"];
        assert_eq!(volume["external"].as_bool(), Some(true));
        assert_eq!(volume["name"].as_str(), Some("ops-loki-abc123_loki-data"));
        let script = copy["command"][2].as_str().unwrap();
        assert!(script.contains("TCP-LISTEN:39871,reuseaddr"));
        assert!(script.contains("-pass env:KEEL_VOLCOPY_KEY"));
        // Every `$` is escaped for Compose's interpolation.
        assert!(!script.replace("$$", "").contains('$'));
        assert_eq!(compose_escape(&source_script(39871)), script);

        let v6 = source_compose("vol", "fd7a:115c:a1e0::1".parse().unwrap(), 40000).unwrap();
        assert_eq!(
            parse(&v6)["services"]["copy"]["ports"][0].as_str(),
            Some("[fd7a:115c:a1e0::1]:40000:40000")
        );
    }

    #[test]
    fn destination_compose_names_the_volume_without_external() {
        let ip: IpAddr = "100.82.86.47".parse().unwrap();
        let file = destination_compose("master-loki-xyz_loki-data", ip, 39871).unwrap();
        let yaml = parse(&file);
        let copy = &yaml["services"]["copy"];
        assert!(copy.get("ports").is_none());
        assert!(copy["volumes"][0].get("read_only").is_none());
        let volume = &yaml["volumes"]["data"];
        assert_eq!(volume["name"].as_str(), Some("master-loki-xyz_loki-data"));
        assert!(volume.get("external").is_none());
        let script = copy["command"][2].as_str().unwrap();
        assert!(script.contains("socat -u TCP:100.82.86.47:39871,connect-timeout=10 -;"));
        assert!(script.contains("openssl enc -d -aes-256-ctr -pbkdf2"));
        assert!(script.contains("ls -A /v"));
        assert!(destination_compose("bad name", ip, 1).is_err());
    }

    #[test]
    fn keys_are_random_hex_and_never_in_the_files() {
        let key = generate_key();
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(key, generate_key());
        let ip: IpAddr = "10.0.0.2".parse().unwrap();
        for file in [
            source_compose("a_b", ip, 39871).unwrap(),
            destination_compose("a_b", ip, 39871).unwrap(),
        ] {
            assert!(!file.contains(&key));
        }
    }

    #[test]
    fn stats_lines_are_parsed_and_compared() {
        let log = [
            "fetch https://dl-cdn.alpinelinux.org/alpine/v3.20/main/x86_64/APKINDEX.tar.gz",
            "KEEL_VOLCOPY stats files=12 dirs=4 links=1 bytes=40960",
            "KEEL_VOLCOPY listening port=39871",
            "KEEL_VOLCOPY done",
        ];
        let source = progress(log);
        assert!(source.done && source.listening && source.error.is_none());
        let from = source.stats.unwrap();
        assert_eq!(from.files, 12);
        assert_eq!(from.bytes, 40960);
        assert!(stats_mismatch(&from, &from).is_empty());
        let to = parse_stats("files=12 dirs=4 links=1 bytes=40000").unwrap();
        assert_eq!(
            stats_mismatch(&from, &to),
            vec!["bytes: origen 40960, destino 40000"]
        );
        assert!(parse_stats("files=1 dirs=2").is_none());
        assert!(parse_stats("files=x dirs=2 links=0 bytes=1").is_none());

        let failed = progress([
            "KEEL_VOLCOPY retry 2",
            "KEEL_VOLCOPY error el volumen destino no está vacío",
        ]);
        assert_eq!(failed.retries, 2);
        assert_eq!(
            failed.error.as_deref(),
            Some("el volumen destino no está vacío")
        );
        assert!(failed.finished());
        assert_eq!(
            progress(["KEEL_VOLCOPYX done", "x KEEL_VOLCOPY done"]),
            Progress::default()
        );
    }

    fn end(role: &str, server: Option<&str>, volume: &str) -> VolumeEnd {
        VolumeEnd {
            service: format!("ops/production/{role}"),
            compose_id: format!("c-{role}"),
            environment_id: "e1".into(),
            server_id: server.map(str::to_owned),
            server: server.unwrap_or(PANEL_HOST).to_owned(),
            app_name: format!("{role}-app"),
            volume: "data".into(),
            docker_volume: volume.into(),
            temporary_compose: format!("volcopy-1234abcd-{role}"),
        }
    }

    #[test]
    fn the_plan_shows_everything_but_the_key() {
        let plan = Plan::new(
            "org".into(),
            "prod".into(),
            PlannedAction::VolumeCopy {
                source: Box::new(end("src", Some("srv-ops"), "loki-app_data")),
                destination: Box::new(end("dst", None, "loki2-app_data")),
                source_address: "100.82.86.47".into(),
                port: DEFAULT_PORT,
                allow_running: false,
                timeout_minutes: DEFAULT_TIMEOUT_MINUTES,
                warnings: vec!["w".into()],
            },
            300,
        )
        .unwrap();
        let shown = plan.safe_output();
        let changes = &shown["changes"];
        assert_eq!(changes["source_address"], "100.82.86.47:39871");
        assert_eq!(changes["from"]["docker_volume"], "loki-app_data");
        assert_eq!(changes["to"]["server"], PANEL_HOST);
        assert_eq!(
            changes["temporary_composes"],
            json!(["volcopy-1234abcd-src", "volcopy-1234abcd-dst"])
        );
        assert_eq!(changes["warnings"][0], "w");
        let stored = serde_json::to_string(&plan).unwrap();
        assert!(!stored.contains(KEY_VAR));
        assert!(crate::dokploy::plan::request_body(&plan).is_err());
        assert_eq!(
            plan.action.operation_name(),
            "volume.copy (composes temporales)"
        );
    }

    #[test]
    fn temporary_names_use_the_short_plan_id() {
        let id = uuid::Uuid::parse_str("1234abcd-0000-4000-8000-000000000000").unwrap();
        assert_eq!(temporary_name(id, "src"), "volcopy-1234abcd-src");
    }
}
