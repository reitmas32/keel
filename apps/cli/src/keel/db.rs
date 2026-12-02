//! `keel db`: the database projects of keel (Postgres or MongoDB services of Dokploy whose
//! roles keel creates, rotates and revokes). Everything goes through the keel
//! server (`/api/databases`): the CLI never connects to the database, and the
//! passwords it shows come from keel once, right after it generates them.

use crate::dokploy::print_json;
use crate::failure::{Kind, fail};
use crate::keel::api::{KeelApi, is_unsupported};
use crate::keel::commands::{Ctx, need_terminal, resolve_repo};
use crate::keel::config::active_org;
use crate::ui;
use anyhow::Result;
use reqwest::Method;
use serde_json::{Map, Value, json};
use std::io::BufRead;

pub const LEVELS: [&str; 4] = ["read", "write", "readwrite", "owner"];

/// One `--access`: `[base.]schema:nivel`. Without a base, keel uses the
/// project's own database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub database: Option<String>,
    pub schema: String,
    pub level: String,
    /// `+create`: also CREATE on the database, so it can create schemas (Postgres).
    pub create_schemas: bool,
}

impl Access {
    fn to_json(&self) -> Value {
        let mut grant = json!({"schema": self.schema, "level": self.level});
        if let Some(database) = &self.database {
            grant["database"] = json!(database);
        }
        if self.create_schemas {
            grant["createSchemas"] = json!(true);
        }
        grant
    }
}

pub fn parse_access(raw: &str) -> std::result::Result<Access, String> {
    let (target, level) = raw
        .rsplit_once(':')
        .ok_or_else(|| format!("{raw}: usa [base.]schema:nivel, p. ej. public:read"))?;
    let level = level.trim().to_lowercase();
    let (level, create_schemas) = match level.strip_suffix("+create") {
        Some(l) => (l.to_owned(), true),
        None => (level, false),
    };
    if !LEVELS.contains(&level.as_str()) {
        return Err(format!(
            "{raw}: el nivel es read, write, readwrite u owner (no {level})"
        ));
    }
    let (database, schema) = match target.split_once('.') {
        Some((d, s)) => (Some(d.trim().to_owned()), s.trim().to_owned()),
        None => (None, target.trim().to_owned()),
    };
    if schema.is_empty() || database.as_deref() == Some("") {
        return Err(format!("{raw}: falta la base o el schema"));
    }
    Ok(Access {
        database,
        schema,
        level,
        create_schemas,
    })
}

pub enum DbAction {
    List,
    Show {
        db: String,
    },
    Link {
        dokploy: String,
        name: Option<String>,
        connect_host: Option<String>,
        connect_port: Option<u16>,
    },
    Set {
        db: String,
        name: Option<String>,
        connect_host: Option<String>,
        connect_port: Option<String>,
    },
    Unlink {
        db: String,
        yes: bool,
    },
    Admin {
        db: String,
        from_dokploy: bool,
        user: Option<String>,
        password_stdin: bool,
        forget: bool,
    },
    Schemas {
        db: String,
    },
    Create(CreateArgs),
    Apply(ApplyArgs),
    Access {
        db: String,
        role: String,
        add: Vec<Access>,
        remove: Vec<String>,
    },
    Rotate {
        db: String,
        role: String,
        yes: bool,
    },
    Revoke {
        db: String,
        role: String,
        yes: bool,
    },
}

pub struct CreateArgs {
    pub db: String,
    pub role: Option<String>,
    pub access: Vec<Access>,
    pub scope: Option<String>,
    pub repo: Option<String>,
    pub env: Option<String>,
    pub adopt: bool,
}

pub struct ApplyArgs {
    pub db: String,
    pub file: std::path::PathBuf,
    pub scope: String,
    pub owner: String,
    pub map: Vec<(String, String)>,
    pub roles: Vec<String>,
    pub dry_run: bool,
    pub yes: bool,
}

/// `servicio=owner/repo`.
pub fn parse_map(raw: &str) -> std::result::Result<(String, String), String> {
    let (service, repo) = raw
        .split_once('=')
        .ok_or_else(|| format!("{raw}: usa servicio=owner/repo"))?;
    let (service, repo) = (service.trim(), repo.trim().to_lowercase());
    if service.is_empty() || repo.split('/').filter(|p| !p.is_empty()).count() != 2 {
        return Err(format!("{raw}: usa servicio=owner/repo"));
    }
    Ok((service.to_owned(), repo))
}

/// One role of a roles.json catalog, as keel will create it.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedRole {
    pub role: String,
    pub service: String,
    pub repo: String,
    pub env: String,
    pub grants: Vec<Value>,
}

/// The roles of a catalog (`{"roles": [{role, service, env, schemas, owns, reads}]}`) as keel
/// grants: `schemas` is write (SELECT, INSERT, UPDATE), `owns` takes the schema over and
/// `reads` is SELECT on the tables named. The database is the project's own.
pub fn plan_catalog(
    catalog: &Value,
    owner: &str,
    map: &[(String, String)],
    only: &[String],
) -> std::result::Result<Vec<PlannedRole>, String> {
    let entries = catalog["roles"]
        .as_array()
        .ok_or("el catálogo no tiene una lista \"roles\"")?;
    let strings =
        |v: &Value, field: &str, role: &str| -> std::result::Result<Vec<String>, String> {
            match v {
                Value::Null => Ok(Vec::new()),
                Value::Array(items) => items
                    .iter()
                    .map(|i| {
                        i.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| format!("{role}: {field} debe ser una lista de nombres"))
                    })
                    .collect(),
                _ => Err(format!("{role}: {field} debe ser una lista de nombres")),
            }
        };
    let mut out = Vec::new();
    for entry in entries {
        let role = str_of(entry, "role").trim().to_owned();
        if role.is_empty() {
            return Err("hay un rol sin \"role\"".into());
        }
        if !only.is_empty() && !only.contains(&role) {
            continue;
        }
        let service = match str_of(entry, "service").trim() {
            "" => role.clone(),
            s => s.to_owned(),
        };
        let repo = map
            .iter()
            .find(|(s, _)| *s == service || *s == role)
            .map(|(_, r)| r.clone())
            .unwrap_or_else(|| format!("{}/{service}", owner.trim().to_lowercase()));
        let env = match str_of(entry, "env").trim() {
            "" => "POSTGRES_DSN".to_owned(),
            e => e.to_owned(),
        };
        let mut seen = Vec::<String>::new();
        let mut take = |schema: &str| -> std::result::Result<(), String> {
            if seen.iter().any(|s| s == schema) {
                return Err(format!("{role}: el schema {schema} aparece dos veces"));
            }
            seen.push(schema.to_owned());
            Ok(())
        };
        let mut grants = Vec::new();
        for schema in strings(&entry["owns"], "owns", &role)? {
            take(&schema)?;
            // Like `make create-roles`, an owner also gets CREATE on the database.
            grants.push(
                json!({"schema": schema, "level": "owner", "existing": true, "createSchemas": true}),
            );
        }
        // "deletes": schemas of "schemas" where it may also DELETE (readwrite instead of write).
        let deletes = strings(&entry["deletes"], "deletes", &role)?;
        let schemas = strings(&entry["schemas"], "schemas", &role)?;
        if let Some(stray) = deletes.iter().find(|d| !schemas.contains(d)) {
            return Err(format!("{role}: deletes.{stray} no está en schemas"));
        }
        for schema in schemas {
            take(&schema)?;
            let level = if deletes.contains(&schema) {
                "readwrite"
            } else {
                "write"
            };
            grants.push(json!({"schema": schema, "level": level}));
        }
        match &entry["reads"] {
            Value::Null => {}
            Value::Object(reads) => {
                for (schema, tables) in reads {
                    take(schema)?;
                    let tables = strings(tables, &format!("reads.{schema}"), &role)?;
                    if tables.is_empty() {
                        return Err(format!("{role}: reads.{schema} no nombra tablas"));
                    }
                    grants.push(json!({"schema": schema, "level": "read", "tables": tables}));
                }
            }
            _ => return Err(format!("{role}: reads debe ser {{schema: [tablas]}}")),
        }
        if grants.is_empty() {
            return Err(format!("{role}: no tiene schemas, owns ni reads"));
        }
        // "create_schemas": CREATE on the database, for services that run CREATE SCHEMA IF NOT EXISTS at startup.
        // keel grants it once per database, so one grant carrying it is enough.
        if entry["create_schemas"] == json!(true) {
            grants[0]["createSchemas"] = json!(true);
        }
        out.push(PlannedRole {
            role,
            service,
            repo,
            env,
            grants,
        });
    }
    if let Some(missing) = only.iter().find(|r| !out.iter().any(|p| &p.role == *r)) {
        return Err(format!("el catálogo no tiene el rol {missing}"));
    }
    Ok(out)
}

/// `ai(dueño), core(sin borrar), public[organizations, auth_user](lectura)`.
fn planned_grants_label(grants: &[Value]) -> String {
    grants
        .iter()
        .map(|g| {
            let level = match str_of(g, "level") {
                "owner" => "dueño",
                "write" => "sin borrar",
                "readwrite" => "con borrado",
                "read" => "lectura",
                other => other,
            };
            match g["tables"].as_array() {
                Some(tables) => format!(
                    "{}[{}]({level})",
                    str_of(g, "schema"),
                    tables
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None => format!("{}({level})", str_of(g, "schema")),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn apply(ctx: &Ctx, db: &Db, args: ApplyArgs) -> Result<()> {
    let raw = std::fs::read_to_string(&args.file).map_err(|e| {
        fail(
            Kind::MissingInput,
            format!("No se pudo leer {}: {e}", args.file.display()),
        )
    })?;
    let catalog: Value = serde_json::from_str(&raw).map_err(|e| {
        fail(
            Kind::MissingInput,
            format!("{} no es JSON válido: {e}", args.file.display()),
        )
    })?;
    let planned = plan_catalog(&catalog, &args.owner, &args.map, &args.roles)
        .map_err(|e| fail(Kind::MissingInput, format!("{}: {e}", args.file.display())))?;
    let database = db.resolve(&args.db).await?;
    if is_mongo(&database) {
        return Err(fail(
            Kind::Error,
            "keel db apply es para Postgres: un catálogo de roles por schema.",
        ));
    }
    let id = str_of(&database, "id").to_owned();
    let current = db
        .call(Method::GET, &format!("/{}", seg(&id)), None)
        .await?;
    let managed: Vec<String> = current["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| str_of(r, "roleName").to_owned())
        .collect();
    let (skipped, todo): (Vec<PlannedRole>, Vec<PlannedRole>) =
        planned.into_iter().partition(|p| managed.contains(&p.role));

    if !ctx.json {
        let c = ctx.colors();
        println!(
            "{}  {} rol(es) en {}, DSN en el scope {}",
            c.bold("Plan"),
            todo.len(),
            str_of(&database, "name"),
            args.scope
        );
        for p in &todo {
            println!(
                "  {}  → {} · {} {}",
                c.bold(&p.role),
                p.repo,
                args.scope,
                p.env
            );
            println!("      {}", c.dim(&planned_grants_label(&p.grants)));
        }
        for p in &skipped {
            println!(
                "  {}",
                c.dim(&format!(
                    "{} ya lo gestiona keel: se salta (keel db rotate para una contraseña nueva)",
                    p.role
                ))
            );
        }
    }
    if args.dry_run || todo.is_empty() {
        if ctx.json {
            return print_json(&json!({
                "ok": true,
                "dryRun": args.dry_run,
                "plan": todo.iter().map(|p| json!({"role": p.role, "repo": p.repo, "scope": args.scope, "env": p.env, "grants": p.grants})).collect::<Vec<_>>(),
                "skipped": skipped.iter().map(|p| p.role.clone()).collect::<Vec<_>>(),
            }));
        }
        if todo.is_empty() {
            ui::info("Nada que crear.");
        }
        return Ok(());
    }
    confirm_or_yes(
        ctx,
        args.yes,
        &format!(
            "¿Crear o adoptar {} rol(es) y escribir sus DSN? Los que ya existen en Postgres reciben contraseña nueva.",
            todo.len()
        ),
    )?;

    let mut results = Vec::new();
    let mut failed = 0;
    for p in &todo {
        let body = json!({
            "roleName": p.role,
            "grants": p.grants,
            "adopt": true,
            "repo": p.repo,
            "scope": args.scope,
            "envVariable": p.env,
        });
        match db
            .call(Method::POST, &format!("/{}/roles", seg(&id)), Some(body))
            .await
        {
            Ok(out) => {
                if !ctx.json {
                    secret_result(ctx, &out, &format!("{} listo.", p.role))?;
                }
                results.push(json!({"role": p.role, "ok": true, "result": out}));
            }
            Err(error) => {
                failed += 1;
                if !ctx.json {
                    ui::warn(&format!("{}: {error}", p.role));
                }
                results.push(json!({"role": p.role, "ok": false, "error": error.to_string()}));
            }
        }
    }
    if ctx.json {
        return print_json(
            &json!({"ok": failed == 0, "results": results, "skipped": skipped.iter().map(|p| p.role.clone()).collect::<Vec<_>>()}),
        );
    }
    if failed > 0 {
        return Err(fail(
            Kind::Error,
            format!(
                "{failed} de {} rol(es) fallaron; los demás quedaron listos.",
                todo.len()
            ),
        ));
    }
    ui::info("Redespliega cada servicio para que use su DSN nuevo.");
    Ok(())
}

/// A path segment: names may have `/` (`proyecto/entorno/pg`).
fn seg(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

struct Db {
    api: KeelApi,
}

impl Db {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        self.api
            .request_value(method, &format!("/databases{path}"), body)
            .await
            .map_err(|error| {
                if is_unsupported(&error) {
                    fail(
                        Kind::KeelUnreachable,
                        "Este servidor de keel no tiene bases de datos (/databases): actualízalo.",
                    )
                } else {
                    error
                }
            })
    }
}

impl Db {
    /// The id of a database by id or name. Names usually have `/`
    /// (`proyecto/entorno/pg`), which proxies may not pass inside a path, so
    /// the CLI always sends the id.
    async fn resolve_id(&self, reference: &str) -> Result<String> {
        Ok(str_of(&self.resolve(reference).await?, "id").to_owned())
    }

    /// The database (as `GET /databases` lists it) by id or name.
    async fn resolve(&self, reference: &str) -> Result<Value> {
        let out = self.call(Method::GET, "", None).await?;
        let databases = out["databases"].as_array().cloned().unwrap_or_default();
        if let Some(d) = databases.iter().find(|d| str_of(d, "id") == reference) {
            return Ok(d.clone());
        }
        let matches: Vec<&Value> = databases
            .iter()
            .filter(|d| str_of(d, "name") == reference)
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(fail(
                Kind::ServiceNotFound,
                format!(
                    "No hay una base de datos {reference} en keel. Vinculadas: {}.",
                    if databases.is_empty() {
                        "ninguna".to_owned()
                    } else {
                        databases
                            .iter()
                            .map(|d| str_of(d, "name"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ),
            )),
            _ => Err(fail(
                Kind::ServiceAmbiguous,
                format!(
                    "Hay {} bases llamadas {reference}: usa su id (keel db list --json).",
                    matches.len()
                ),
            )),
        }
    }
}

fn connect(ctx: &Ctx) -> Result<Db> {
    let org = active_org(&ctx.home, ctx.org.as_deref())?;
    Ok(Db {
        api: KeelApi::for_org(&org)?,
    })
}

fn confirm_or_yes(ctx: &Ctx, yes: bool, question: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !ui::interactive() || ctx.json {
        return Err(need_terminal("-y para confirmar"));
    }
    if !ui::confirm(question)? {
        return Err(fail(Kind::Cancelled, "Cancelado."));
    }
    Ok(())
}

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn is_mongo(database: &Value) -> bool {
    database["engine"] == "mongo"
}

/// `Postgres` or `MongoDB` (servers from before MongoDB only had Postgres).
fn engine_label(database: &Value) -> &'static str {
    if is_mongo(database) {
        "MongoDB"
    } else {
        "Postgres"
    }
}

pub async fn db(ctx: &Ctx, action: DbAction) -> Result<()> {
    let db = connect(ctx)?;
    match action {
        DbAction::List => list(ctx, &db).await,
        DbAction::Show { db: name } => show(ctx, &db, &name).await,
        DbAction::Link {
            dokploy,
            name,
            connect_host,
            connect_port,
        } => {
            let mut body = json!({ "dokploy": dokploy });
            if let Some(n) = name {
                body["name"] = json!(n);
            }
            if let Some(h) = connect_host {
                body["connectHost"] = json!(h);
            }
            if let Some(p) = connect_port {
                body["connectPort"] = json!(p);
            }
            let out = db.call(Method::POST, "", Some(body)).await?;
            if ctx.json {
                return print_json(&json!({"ok": true, "database": out["database"]}));
            }
            let d = &out["database"];
            ui::success(&format!(
                "{} vinculada ({}:{}/{}).",
                str_of(d, "name"),
                str_of(d, "host"),
                d["port"],
                str_of(d, "databaseName")
            ));
            println!(
                "  Siguiente: keel db admin {} --from-dokploy (o --user <admin>)",
                shell_word(str_of(d, "name"))
            );
            Ok(())
        }
        DbAction::Set {
            db: name,
            name: new_name,
            connect_host,
            connect_port,
        } => {
            let mut body = Map::new();
            if let Some(n) = new_name {
                body.insert("name".into(), json!(n));
            }
            // An empty value clears the override.
            if let Some(h) = connect_host {
                body.insert("connectHost".into(), json!(h));
            }
            if let Some(p) = connect_port {
                body.insert("connectPort".into(), json!(p));
            }
            if body.is_empty() {
                return Err(fail(
                    Kind::MissingInput,
                    "Nada que cambiar: usa --name, --connect-host o --connect-port.",
                ));
            }
            let out = db
                .call(
                    Method::PATCH,
                    &format!("/{}", seg(&db.resolve_id(&name).await?)),
                    Some(Value::Object(body)),
                )
                .await?;
            if ctx.json {
                return print_json(&json!({"ok": true, "database": out["database"]}));
            }
            ui::success(&format!("{} guardada.", str_of(&out["database"], "name")));
            Ok(())
        }
        DbAction::Unlink { db: name, yes } => {
            confirm_or_yes(
                ctx,
                yes,
                &format!(
                    "¿Desvincular {name}? keel olvida sus credenciales; los usuarios quedan en la base."
                ),
            )?;
            let out = db
                .call(
                    Method::DELETE,
                    &format!("/{}", seg(&db.resolve_id(&name).await?)),
                    None,
                )
                .await?;
            if ctx.json {
                return print_json(
                    &json!({"ok": true, "unlinked": out["unlinked"], "rolesKept": out["rolesKept"]}),
                );
            }
            ui::success(&format!("{} desvinculada.", str_of(&out, "unlinked")));
            let kept: Vec<&str> = out["rolesKept"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !kept.is_empty() {
                ui::warn(&format!("Siguen en la base: {}.", kept.join(", ")));
            }
            Ok(())
        }
        DbAction::Admin {
            db: name,
            from_dokploy,
            user,
            password_stdin,
            forget,
        } => admin(ctx, &db, &name, from_dokploy, user, password_stdin, forget).await,
        DbAction::Schemas { db: name } => {
            let out = db
                .call(
                    Method::GET,
                    &format!("/{}/schemas", seg(&db.resolve_id(&name).await?)),
                    None,
                )
                .await?;
            if ctx.json {
                return print_json(&json!({"ok": true, "databases": out["databases"]}));
            }
            for d in out["databases"].as_array().into_iter().flatten() {
                println!("{}", ctx.colors().bold(str_of(d, "database")));
                if let Some(error) = d["error"].as_str() {
                    println!("  {}", ctx.colors().dim(error));
                }
                for s in d["schemas"].as_array().into_iter().flatten() {
                    println!("  {}", s.as_str().unwrap_or_default());
                }
            }
            Ok(())
        }
        DbAction::Create(args) => create(ctx, &db, args).await,
        DbAction::Apply(args) => apply(ctx, &db, args).await,
        DbAction::Access {
            db: name,
            role,
            add,
            remove,
        } => access(ctx, &db, &name, &role, add, remove).await,
        DbAction::Rotate {
            db: name,
            role,
            yes,
        } => {
            confirm_or_yes(
                ctx,
                yes,
                &format!("¿Rotar la contraseña de {role}? La actual deja de funcionar ya."),
            )?;
            let out = db
                .call(
                    Method::POST,
                    &format!(
                        "/{}/roles/{}/rotate",
                        seg(&db.resolve_id(&name).await?),
                        seg(&role)
                    ),
                    None,
                )
                .await?;
            secret_result(ctx, &out, &format!("Contraseña de {role} rotada."))
        }
        DbAction::Revoke {
            db: name,
            role,
            yes,
        } => {
            confirm_or_yes(
                ctx,
                yes,
                &format!(
                    "¿Revocar {role}? keel lo borra de la base (en Postgres, lo que posee pasa al admin)."
                ),
            )?;
            let out = db
                .call(
                    Method::DELETE,
                    &format!(
                        "/{}/roles/{}",
                        seg(&db.resolve_id(&name).await?),
                        seg(&role)
                    ),
                    None,
                )
                .await?;
            if ctx.json {
                return print_json(
                    &json!({"ok": true, "role": out["role"], "existed": out["existed"]}),
                );
            }
            if out["existed"].as_bool().unwrap_or(true) {
                ui::success(&format!("{role} revocado y borrado de la base."));
            } else {
                ui::info(&format!("{role} ya no existía en la base; keel lo olvidó."));
            }
            Ok(())
        }
    }
}

fn shell_word(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:".contains(c))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

async fn list(ctx: &Ctx, db: &Db) -> Result<()> {
    let out = db.call(Method::GET, "", None).await?;
    if ctx.json {
        return print_json(
            &json!({"ok": true, "enabled": out["enabled"], "databases": out["databases"]}),
        );
    }
    let c = ctx.colors();
    if out["enabled"] == false {
        ui::warn(
            "La gestión de credenciales está desactivada: falta KEEL_SECRETS_KEY en el servidor.",
        );
    }
    let databases = out["databases"].as_array().cloned().unwrap_or_default();
    if databases.is_empty() {
        ui::info(
            "No hay bases de datos vinculadas. Vincula una con `keel db link <url-de-dokploy>`.",
        );
        return Ok(());
    }
    let width = databases
        .iter()
        .map(|d| ui::width(str_of(d, "name")))
        .max()
        .unwrap_or(0);
    for d in &databases {
        let admin = match d["admin"]["user"].as_str() {
            Some(user) => format!("admin {user}"),
            None => c.yellow("sin admin"),
        };
        println!(
            "{}  {:<8}  {}  {} · {} credencial(es)",
            c.bold(&ui::pad_end(str_of(d, "name"), width)),
            engine_label(d),
            c.dim(&format!(
                "{}:{}/{}",
                str_of(d, "host"),
                d["port"],
                str_of(d, "databaseName")
            )),
            admin,
            d["roleCount"].as_u64().unwrap_or(0)
        );
    }
    Ok(())
}

fn grants_label(grants: &Value) -> String {
    grants
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| match str_of(g, "schema") {
            // MongoDB: an access is a database.
            "" => format!("{}:{}", str_of(g, "database"), str_of(g, "level")),
            schema => format!(
                "{}.{schema}:{}{}",
                str_of(g, "database"),
                str_of(g, "level"),
                if g["createSchemas"] == json!(true) {
                    "+create"
                } else {
                    ""
                }
            ),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn show(ctx: &Ctx, db: &Db, name: &str) -> Result<()> {
    let out = db
        .call(
            Method::GET,
            &format!("/{}", seg(&db.resolve_id(name).await?)),
            None,
        )
        .await?;
    if ctx.json {
        return print_json(
            &json!({"ok": true, "enabled": out["enabled"], "database": out["database"], "roles": out["roles"]}),
        );
    }
    let c = ctx.colors();
    let d = &out["database"];
    println!("{}  {}", c.bold(str_of(d, "name")), c.dim(engine_label(d)));
    println!(
        "  host interno  {}:{}  base {}",
        str_of(d, "host"),
        d["port"],
        str_of(d, "databaseName")
    );
    if let Some(host) = d["connectHost"].as_str() {
        let port = d["connectPort"]
            .as_u64()
            .or(d["port"].as_u64())
            .unwrap_or(5432);
        println!("  keel conecta  {host}:{port}");
    }
    match d["admin"]["user"].as_str() {
        Some(user) => println!(
            "  admin         {user} ({})",
            if d["admin"]["source"] == "dokploy" {
                "de Dokploy"
            } else {
                "escrito a mano"
            }
        ),
        None => println!("  admin         {}", c.yellow("sin credenciales de admin")),
    }
    println!("  dokploy       {}", str_of(d, "dokployUrl"));
    let roles = out["roles"].as_array().cloned().unwrap_or_default();
    println!("\n  {}", c.bold("Credenciales gestionadas"));
    if roles.is_empty() {
        println!("  {}", c.dim("ninguna"));
    }
    for r in &roles {
        let env = match &r["env"] {
            Value::Object(e) => format!(
                "→ {} · {} {}",
                e["repo"].as_str().unwrap_or_default(),
                e["scope"].as_str().unwrap_or_default(),
                e["variable"].as_str().unwrap_or_default()
            ),
            _ => "mostrada una vez".to_owned(),
        };
        println!(
            "  {}  {}  {}",
            c.bold(str_of(r, "roleName")),
            grants_label(&r["grants"]),
            c.dim(&env)
        );
    }
    Ok(())
}

fn read_password_stdin() -> Result<String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let password = line.trim_end_matches(['\r', '\n']).to_owned();
    if password.is_empty() {
        return Err(fail(
            Kind::MissingInput,
            "--password-stdin no recibió ninguna contraseña.",
        ));
    }
    Ok(password)
}

async fn admin(
    ctx: &Ctx,
    db: &Db,
    name: &str,
    from_dokploy: bool,
    user: Option<String>,
    password_stdin: bool,
    forget: bool,
) -> Result<()> {
    let path = format!("/{}/admin", seg(&db.resolve_id(name).await?));
    if forget {
        db.call(Method::DELETE, &path, None).await?;
        if ctx.json {
            return print_json(&json!({"ok": true, "cleared": true}));
        }
        ui::success(&format!("keel olvidó las credenciales de admin de {name}."));
        return Ok(());
    }
    let body = if from_dokploy {
        json!({"source": "dokploy"})
    } else {
        let user = match user {
            Some(u) => u,
            None if ui::interactive() && !ctx.json => ui::ask("Usuario admin", "postgres o mongo")?,
            None => return Err(need_terminal("--user o --from-dokploy")),
        };
        // Never from argv: it would stay in the shell history and in `ps`.
        let password = if password_stdin {
            read_password_stdin()?
        } else if ui::interactive() && !ctx.json {
            ui::secret(&format!("Contraseña de {user}"))?
        } else {
            return Err(need_terminal("la contraseña con --password-stdin"));
        };
        json!({"source": "manual", "user": user, "password": password})
    };
    let out = db.call(Method::PUT, &path, Some(body)).await?;
    if ctx.json {
        return print_json(&json!({"ok": true, "admin": out}));
    }
    ui::success(&format!(
        "Conectado como {}{} (versión {}). Credenciales guardadas cifradas en keel.",
        str_of(&out, "user"),
        if out["superuser"] == true {
            " (superusuario)"
        } else {
            ""
        },
        str_of(&out, "serverVersion")
    ));
    Ok(())
}

/// Asks for the accesses at the terminal, from the databases and schemas keel
/// sees live. In MongoDB an access is a database (an owner's may be new).
async fn pick_access(db: &Db, id: &str, mongo: bool) -> Result<Vec<Access>> {
    let out = db
        .call(Method::GET, &format!("/{}/schemas", seg(id)), None)
        .await?;
    let databases: Vec<(String, Vec<String>)> = out["databases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["error"].is_null())
        .map(|d| {
            (
                str_of(d, "database").to_owned(),
                d["schemas"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            )
        })
        .collect();
    if databases.is_empty() {
        return Err(fail(
            Kind::Error,
            "keel no ve ninguna base en este servidor.",
        ));
    }
    let mut access = Vec::new();
    if mongo {
        loop {
            let level_options: Vec<(String, Option<String>)> = vec![
                ("read".into(), Some("rol read".into())),
                ("readwrite".into(), Some("rol readWrite".into())),
                (
                    "owner".into(),
                    Some("rol dbOwner, en una base nueva o existente".into()),
                ),
            ];
            let level =
                ["read", "readwrite", "owner"][ui::select("Nivel", &level_options, 0)?].to_owned();
            let database = if level == "owner" {
                ui::ask("Base", "webhooks")?
            } else {
                let options: Vec<(String, Option<String>)> =
                    databases.iter().map(|(d, _)| (d.clone(), None)).collect();
                databases[ui::select("Base", &options, 0)?].0.clone()
            };
            access.push(Access {
                database: Some(database),
                schema: String::new(),
                level,
                create_schemas: false,
            });
            if !ui::confirm("¿Agregar otra base?")? {
                return Ok(access);
            }
        }
    }
    loop {
        let options: Vec<(String, Option<String>)> =
            databases.iter().map(|(d, _)| (d.clone(), None)).collect();
        let (database, schemas) = &databases[ui::select("Base", &options, 0)?];
        let level_options: Vec<(String, Option<String>)> = vec![
            ("read".into(), Some("SELECT".into())),
            (
                "write".into(),
                Some("SELECT, INSERT, UPDATE (sin DELETE)".into()),
            ),
            (
                "readwrite".into(),
                Some("SELECT, INSERT, UPDATE, DELETE".into()),
            ),
            ("owner".into(), Some("un schema nuevo, suyo".into())),
        ];
        let level = LEVELS[ui::select("Nivel", &level_options, 0)?].to_owned();
        let schema = if level == "owner" {
            ui::ask("Nombre del schema nuevo", "webhooks")?
        } else {
            let options: Vec<(String, Option<String>)> =
                schemas.iter().map(|s| (s.clone(), None)).collect();
            if options.is_empty() {
                return Err(fail(
                    Kind::Error,
                    format!("{database} no tiene schemas visibles."),
                ));
            }
            schemas[ui::select("Schema", &options, 0)?].clone()
        };
        access.push(Access {
            database: Some(database.clone()),
            schema,
            level,
            create_schemas: false,
        });
        if !ui::confirm("¿Agregar otro acceso?")? {
            return Ok(access);
        }
    }
}

async fn create(ctx: &Ctx, db: &Db, args: CreateArgs) -> Result<()> {
    let interactive = ui::interactive() && !ctx.json;
    let database = db.resolve(&args.db).await?;
    let id = str_of(&database, "id").to_owned();
    let role = match args.role {
        Some(r) => r,
        None if interactive => ui::ask("Nombre del rol", "webhooks_dev")?,
        None => return Err(need_terminal("el nombre del rol")),
    };
    let access = if !args.access.is_empty() {
        args.access
    } else if interactive {
        pick_access(db, &id, is_mongo(&database)).await?
    } else {
        return Err(need_terminal(
            "al menos un --access [base.]schema:nivel (base:nivel en MongoDB)",
        ));
    };
    let mut body = json!({
        "roleName": role,
        "grants": access.iter().map(Access::to_json).collect::<Vec<_>>(),
    });
    if args.adopt {
        body["adopt"] = json!(true);
    }
    if let Some(scope) = &args.scope {
        // The repo of this folder unless --repo names another.
        let repo = match args.repo {
            Some(r) => r,
            None => resolve_repo(ctx, "escribir el DSN en un scope")?.repo,
        };
        body["repo"] = json!(repo);
        body["scope"] = json!(scope);
        if let Some(env) = &args.env {
            body["envVariable"] = json!(env);
        }
    } else if args.repo.is_some() || args.env.is_some() {
        return Err(fail(
            Kind::MissingInput,
            "--repo y --env van con --scope (el scope cuyo env recibe el DSN).",
        ));
    }
    let out = db
        .call(Method::POST, &format!("/{}/roles", seg(&id)), Some(body))
        .await?;
    secret_result(ctx, &out, &format!("Rol {role} creado."))
}

/// The grants after `--add` and `--remove`: an added schema already there changes level;
/// a removed one must be there. Without a base, the project's own database.
pub fn edit_grants(
    current: &[Value],
    add: &[Access],
    remove: &[String],
    default_db: &str,
    mongo: bool,
) -> std::result::Result<Vec<Value>, String> {
    // In MongoDB a grant is a database (its `schema` is empty): `--remove pagos` names it.
    let key = |g: &Value| -> (String, String) {
        (
            str_of(g, "database").to_owned(),
            str_of(g, "schema").to_owned(),
        )
    };
    let target = |raw: &str| -> (String, String) {
        if mongo {
            return (raw.trim().to_owned(), String::new());
        }
        match raw.split_once('.') {
            Some((d, s)) => (d.trim().to_owned(), s.trim().to_owned()),
            None => (default_db.to_owned(), raw.trim().to_owned()),
        }
    };
    let mut grants: Vec<Value> = current.to_vec();
    for raw in remove {
        let wanted = target(raw);
        let before = grants.len();
        grants.retain(|g| key(g) != wanted);
        if grants.len() == before {
            return Err(format!("{raw}: el rol no tiene ese acceso"));
        }
    }
    for a in add {
        let database = a.database.clone().unwrap_or_else(|| default_db.to_owned());
        let (database, schema) = if mongo {
            (
                a.database.clone().unwrap_or_else(|| a.schema.clone()),
                String::new(),
            )
        } else {
            (database, a.schema.clone())
        };
        let mut grant = json!({"database": database, "schema": schema, "level": a.level});
        if a.create_schemas && !mongo {
            grant["createSchemas"] = json!(true);
        }
        if let Some(existing) = grants
            .iter_mut()
            .find(|g| key(g) == (database.clone(), schema.clone()))
        {
            // A new level on a schema the role already has: an owner keeps owning what is there.
            if a.level == "owner" && !mongo {
                grant["existing"] = json!(true);
            }
            *existing = grant;
        } else {
            grants.push(grant);
        }
    }
    if grants.is_empty() {
        return Err("el rol se quedaría sin accesos: usa keel db revoke para borrarlo".into());
    }
    Ok(grants)
}

async fn access(
    ctx: &Ctx,
    db: &Db,
    name: &str,
    role: &str,
    add: Vec<Access>,
    remove: Vec<String>,
) -> Result<()> {
    let database = db.resolve(name).await?;
    let id = str_of(&database, "id").to_owned();
    let out = db
        .call(Method::GET, &format!("/{}", seg(&id)), None)
        .await?;
    let managed = out["roles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| str_of(r, "roleName") == role || str_of(r, "id") == role)
        .cloned()
        .ok_or_else(|| {
            fail(
                Kind::ServiceNotFound,
                format!(
                    "keel no gestiona un rol {role} en {}.",
                    str_of(&database, "name")
                ),
            )
        })?;
    let current = managed["grants"].as_array().cloned().unwrap_or_default();
    if add.is_empty() && remove.is_empty() {
        if ctx.json {
            return print_json(&json!({"ok": true, "role": role, "grants": current}));
        }
        println!("{role}  {}", grants_label(&managed["grants"]));
        return Ok(());
    }
    let grants = edit_grants(
        &current,
        &add,
        &remove,
        str_of(&database, "databaseName"),
        is_mongo(&database),
    )
    .map_err(|e| fail(Kind::MissingInput, e))?;
    let out = db
        .call(
            Method::PATCH,
            &format!("/{}/roles/{}", seg(&id), seg(role)),
            Some(json!({"grants": grants})),
        )
        .await?;
    if ctx.json {
        let mut value = out.clone();
        value["ok"] = json!(true);
        return print_json(&value);
    }
    if out["changed"] == false {
        ui::info("Sin cambios.");
    } else {
        ui::success(&format!(
            "Accesos de {role}: {}",
            grants_label(&out["role"]["grants"])
        ));
    }
    for warning in out["warnings"].as_array().into_iter().flatten() {
        ui::warn(warning.as_str().unwrap_or_default());
    }
    Ok(())
}

/// Prints what keel answered after creating or rotating a role: where it wrote
/// the DSN, or the password and DSN, shown only this once.
fn secret_result(ctx: &Ctx, out: &Value, done: &str) -> Result<()> {
    if ctx.json {
        let mut value = out.clone();
        value["ok"] = json!(true);
        return print_json(&value);
    }
    ui::success(done);
    for warning in out["warnings"].as_array().into_iter().flatten() {
        ui::warn(warning.as_str().unwrap_or_default());
    }
    if let Some(written) = out["written"].as_str() {
        ui::info(&format!(
            "DSN escrito en {written}. Redespliega el scope para que lo use."
        ));
    }
    if let Some(error) = out["envError"].as_str() {
        ui::warn(error);
    }
    if let (Some(password), Some(dsn)) = (out["password"].as_str(), out["dsn"].as_str()) {
        let c = ctx.colors();
        println!();
        println!("  {}  {password}", c.bold("Contraseña"));
        println!("  {}  {dsn}", c.bold("DSN       "));
        println!();
        ui::warn("keel no la vuelve a mostrar: guárdala ahora (si se pierde, `keel db rotate`).");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_access() {
        assert_eq!(
            parse_access("public:read").unwrap(),
            Access {
                database: None,
                schema: "public".into(),
                level: "read".into(),
                create_schemas: false,
            }
        );
        assert_eq!(
            parse_access("konectus.pagos:ReadWrite").unwrap(),
            Access {
                database: Some("konectus".into()),
                schema: "pagos".into(),
                level: "readwrite".into(),
                create_schemas: false,
            }
        );
        assert!(parse_access("public").unwrap_err().contains("schema:nivel"));
        assert_eq!(parse_access("public:write").unwrap().level, "write");
        assert!(
            parse_access("public:admin")
                .unwrap_err()
                .contains("readwrite")
        );
        assert!(parse_access(".public:read").is_err());
        assert_eq!(
            parse_access("app.hooks:owner").unwrap().to_json(),
            json!({"database": "app", "schema": "hooks", "level": "owner"})
        );
        assert_eq!(
            parse_access("hooks:owner").unwrap().to_json(),
            json!({"schema": "hooks", "level": "owner"})
        );
    }

    #[test]
    fn plans_deletes_as_readwrite() {
        let catalog = json!({"roles": [
            {"role": "konectus_api", "service": "konectus-api", "schemas": ["public", "core"], "deletes": ["public"]}
        ]});
        let plan = plan_catalog(&catalog, "konectus-io", &[], &[]).unwrap();
        assert_eq!(
            plan[0].grants,
            vec![
                json!({"schema": "public", "level": "readwrite"}),
                json!({"schema": "core", "level": "write"}),
            ]
        );
        assert_eq!(
            planned_grants_label(&plan[0].grants),
            "public(con borrado), core(sin borrar)"
        );
        let bad = json!({"roles": [{"role": "x", "schemas": ["core"], "deletes": ["public"]}]});
        assert!(
            plan_catalog(&bad, "konectus-io", &[], &[])
                .unwrap_err()
                .contains("deletes.public")
        );
    }

    #[test]
    fn plans_a_roles_catalog() {
        let catalog = json!({"roles": [
            {"role": "ai_api", "service": "ai-api", "env": "POSTGRES_DSN", "owns": ["ai"]},
            {"role": "connector_email", "service": "email-connector", "env": "POSTGRESQL_DSN", "schemas": ["connectors"], "create_schemas": true},
            {"role": "payments_api", "service": "payments-api", "schemas": ["payments"],
             "reads": {"public": ["organizations", "auth_user"]}}
        ]});
        let map = vec![(
            "email-connector".to_owned(),
            "konectus-io/connector-email".to_owned(),
        )];
        let plan = plan_catalog(&catalog, "Konectus-IO", &map, &[]).unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].repo, "konectus-io/ai-api");
        assert_eq!(
            plan[0].grants,
            vec![
                json!({"schema": "ai", "level": "owner", "existing": true, "createSchemas": true})
            ]
        );
        assert_eq!(plan[1].repo, "konectus-io/connector-email");
        assert_eq!(
            plan[1].grants,
            vec![json!({"schema": "connectors", "level": "write", "createSchemas": true})]
        );
        assert_eq!(plan[1].env, "POSTGRESQL_DSN");
        assert_eq!(plan[2].env, "POSTGRES_DSN");
        assert_eq!(
            plan[2].grants,
            vec![
                json!({"schema": "payments", "level": "write"}),
                json!({"schema": "public", "level": "read", "tables": ["organizations", "auth_user"]}),
            ]
        );
        assert_eq!(
            planned_grants_label(&plan[2].grants),
            "payments(sin borrar), public[organizations, auth_user](lectura)"
        );

        let only = plan_catalog(&catalog, "konectus-io", &[], &["ai_api".to_owned()]).unwrap();
        assert_eq!(only.len(), 1);
        assert!(
            plan_catalog(&catalog, "konectus-io", &[], &["nope".to_owned()])
                .unwrap_err()
                .contains("nope")
        );
        let twice = json!({"roles": [{"role": "x", "schemas": ["a"], "owns": ["a"]}]});
        assert!(
            plan_catalog(&twice, "o", &[], &[])
                .unwrap_err()
                .contains("dos veces")
        );
        assert!(parse_map("svc=org/repo").is_ok());
        assert!(parse_map("svc=repo").is_err());
    }

    #[test]
    fn edits_grants() {
        let current = vec![
            json!({"database": "app", "schema": "public", "level": "read"}),
            json!({"database": "app", "schema": "hooks", "level": "owner"}),
        ];
        let grants = edit_grants(
            &current,
            &[
                parse_access("public:write").unwrap(),
                parse_access("other.x:read+create").unwrap(),
            ],
            &["hooks".into()],
            "app",
            false,
        )
        .unwrap();
        assert_eq!(
            grants,
            vec![
                json!({"database": "app", "schema": "public", "level": "write"}),
                json!({"database": "other", "schema": "x", "level": "read", "createSchemas": true}),
            ]
        );
        assert!(
            edit_grants(&current, &[], &["nope".into()], "app", false)
                .unwrap_err()
                .contains("nope")
        );
        assert!(
            edit_grants(
                &current,
                &[],
                &["public".into(), "app.hooks".into()],
                "app",
                false
            )
            .unwrap_err()
            .contains("revoke")
        );
        let mongo = vec![json!({"database": "eventos", "schema": "", "level": "read"})];
        assert_eq!(
            edit_grants(
                &mongo,
                &[parse_access("eventos:readwrite").unwrap()],
                &[],
                "admin",
                true
            )
            .unwrap(),
            vec![json!({"database": "eventos", "schema": "", "level": "readwrite"})]
        );
    }

    #[test]
    fn encodes_names_as_path_segments() {
        assert_eq!(seg("prod/env/pg db"), "prod%2Fenv%2Fpg%20db");
        assert_eq!(shell_word("a/b"), "a/b");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
    }
}
