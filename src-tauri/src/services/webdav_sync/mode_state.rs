//! `mode-state.enc`: the Claude mode of the uploading device, next to the snapshot.
//!
//! The snapshot carries only the database. Whether Claude runs in direct, routing or
//! stack mode, and which providers are stacked, lives in `live-state.json`, which is
//! device-local. This companion carries the public choice and nothing else: never the
//! contract, the recorded writes or a pending operation. Always encrypted.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::database::Database;
use crate::error::AppError;
use crate::live::engine::DeviceStore;
use crate::mode::state::{self, Mode, StackState};
use crate::services::sync_protocol::validate_sql_user_version_for_import;

pub(super) const REMOTE_MODE_STATE: &str = "mode-state.enc";
pub(super) const MAX_BYTES: u64 = 256 * 1024;

const FORMAT: &str = "cc-switch-mode-state";
const VERSION: u32 = 1;
const APP: &str = "claude";
const STACK_FIELDS: [&str; 4] = ["enabled", "members", "keys", "role_bindings"];

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct ModeStateFile {
    format: String,
    version: u32,
    apps: BTreeMap<String, AppMode>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AppMode {
    mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_route: Option<String>,
    #[serde(default)]
    stack: Map<String, Value>,
}

fn invalid(reason: impl std::fmt::Display) -> AppError {
    AppError::Config(format!("WebDAV {REMOTE_MODE_STATE}: {reason}"))
}

fn claude_provider_ids(db: &Database) -> Result<HashSet<String>, AppError> {
    Ok(db.get_all_providers(APP)?.into_keys().collect())
}

/// Provider ids a tier binding points at.
fn binding_ids(stack: &Map<String, Value>) -> Result<Vec<(String, String)>, AppError> {
    let Some(bindings) = stack.get("role_bindings") else {
        return Ok(Vec::new());
    };
    bindings
        .as_object()
        .ok_or_else(|| invalid("role_bindings is not an object"))?
        .iter()
        .filter(|(_, target)| !target.is_null())
        .map(|(role, target)| {
            target
                .get("providerId")
                .and_then(Value::as_str)
                .map(|id| (role.clone(), id.to_string()))
                .ok_or_else(|| invalid("a role binding has no provider"))
        })
        .collect()
}

/// This device's Claude mode as plaintext JSON.
///
/// The key register keeps the keys of deleted providers forever and the stack skips
/// members that are gone. Another device cannot resolve either, so both stay behind.
pub(super) fn export(db: &Database, store: &DeviceStore) -> Result<Vec<u8>, AppError> {
    let known = claude_provider_ids(db)?;
    let mode = state::mode_state(store, APP)?;
    let mut stack = state::stack(store, APP)?;
    stack.members.retain(|id| known.contains(id));
    stack.keys.retain(|_, id| known.contains(id));

    let serialized =
        serde_json::to_value(&stack).map_err(|source| AppError::JsonSerialize { source })?;
    let mut fields = Map::new();
    for name in STACK_FIELDS {
        if let Some(value) = serialized.get(name) {
            fields.insert(name.to_string(), value.clone());
        }
    }
    for (role, id) in binding_ids(&fields)? {
        if !known.contains(&id) {
            if let Some(bindings) = fields
                .get_mut("role_bindings")
                .and_then(Value::as_object_mut)
            {
                bindings.remove(&role);
            }
        }
    }

    let file = ModeStateFile {
        format: FORMAT.to_string(),
        version: VERSION,
        apps: BTreeMap::from([(
            APP.to_string(),
            AppMode {
                mode: mode.mode.unwrap_or(Mode::Direct),
                proxy_route: mode.proxy_route,
                stack: fields,
            },
        )]),
    };
    validate(&file, &known)?;
    serde_json::to_vec(&file).map_err(|source| AppError::JsonSerialize { source })
}

pub(super) fn parse(bytes: &[u8]) -> Result<ModeStateFile, AppError> {
    let file: ModeStateFile =
        serde_json::from_slice(bytes).map_err(|_| invalid("not a valid mode state"))?;
    if file.format != FORMAT || file.version != VERSION {
        return Err(invalid("unsupported format or version, update cc-switch"));
    }
    Ok(file)
}

fn stack_state(app: &AppMode) -> Result<StackState, AppError> {
    let fields: Map<String, Value> = STACK_FIELDS
        .iter()
        .filter_map(|name| Some((name.to_string(), app.stack.get(*name)?.clone())))
        .collect();
    serde_json::from_value(Value::Object(fields)).map_err(|_| invalid("not a valid stack"))
}

fn validate(file: &ModeStateFile, known: &HashSet<String>) -> Result<(), AppError> {
    let Some(app) = file.apps.get(APP) else {
        return Ok(());
    };
    let stack = stack_state(app)?;
    if app.mode == Mode::Proxy {
        match &app.proxy_route {
            Some(route) if known.contains(route) => {}
            _ => return Err(invalid("the default route is not a synced provider")),
        }
    }
    let bound = binding_ids(&app.stack)?;
    let mut referenced = stack
        .members
        .iter()
        .chain(stack.keys.values())
        .chain(bound.iter().map(|(_, id)| id));
    if referenced.any(|id| !known.contains(id)) {
        return Err(invalid("it names a provider that is not in the snapshot"));
    }
    Ok(())
}

/// Checks the file against the providers in `db_sql` before anything local changes.
pub(super) fn check_against_snapshot(file: &ModeStateFile, db_sql: &[u8]) -> Result<(), AppError> {
    let sql = std::str::from_utf8(db_sql).map_err(|_| invalid("the snapshot is not UTF-8"))?;
    validate_sql_user_version_for_import(sql)?;
    let snapshot = Database::memory()?;
    snapshot.import_sql_string_for_sync(sql)?;
    validate(file, &claude_provider_ids(&snapshot)?)
}

/// Replaces the choice of mode. `attached`, `contract`, `written` and `pending` describe
/// the client files of this device and stay; `proxy stack apply` brings those files in line.
pub(super) fn import(file: ModeStateFile, store: &DeviceStore) -> Result<(), AppError> {
    let Some(app) = file.apps.get(APP) else {
        return Ok(());
    };
    let stack = stack_state(app)?;
    state::update(store, |live| {
        let entry = live.apps.entry(APP.to_string()).or_default();
        entry.mode = Some(app.mode);
        entry.proxy_route = app.proxy_route.clone();
        entry.stack = stack;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn db_with(ids: &[&str]) -> Database {
        let db = Database::memory().unwrap();
        for id in ids {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config, meta)
                 VALUES (?1, 'claude', ?1, '{}', '{}')",
                [id],
            )
            .unwrap();
        }
        db
    }

    fn write_state(store: &DeviceStore, claude: Value) {
        let state = json!({"version": 1, "apps": {"claude": claude, "codex": {"mode": "direct"}}});
        std::fs::write(store.state_path(), state.to_string()).unwrap();
    }

    fn read_claude(store: &DeviceStore) -> Value {
        let state: Value =
            serde_json::from_slice(&std::fs::read(store.state_path()).unwrap()).unwrap();
        state["apps"]["claude"].clone()
    }

    fn stacked() -> Value {
        json!({
            "mode": "proxy", "attached": true, "proxy_route": "a",
            "contract": {"version": 1, "key": "device-only", "exclusive": {"X": "secret"}},
            "stack": {
                "enabled": true, "members": ["a", "b", "gone"],
                "keys": {"one": "a", "two": "b", "old": "gone"},
                "role_bindings": {
                    "opus": {"providerId": "b", "modelId": "m"},
                    "haiku": {"providerId": "gone", "modelId": "m"}
                }
            }
        })
    }

    #[test]
    fn export_carries_only_the_choice_and_resolvable_providers() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::at(dir.path());
        write_state(&store, stacked());
        let bytes = export(&db_with(&["a", "b"]), &store).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"format": FORMAT, "version": 1, "apps": {"claude": {
                "mode": "proxy", "proxy_route": "a",
                "stack": {
                    "enabled": true, "members": ["a", "b"], "keys": {"one": "a", "two": "b"},
                    "role_bindings": {"opus": {"providerId": "b", "modelId": "m"}}
                }
            }}})
        );
    }

    #[test]
    fn a_device_that_never_chose_a_mode_exports_direct() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = export(&db_with(&[]), &DeviceStore::at(dir.path())).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["apps"]["claude"]["mode"], "direct");
    }

    #[test]
    fn a_missing_default_route_is_not_exported() {
        let dir = tempfile::tempdir().unwrap();
        let store = DeviceStore::at(dir.path());
        write_state(&store, stacked());
        assert!(export(&db_with(&["b"]), &store).is_err());
    }

    #[test]
    fn import_keeps_device_facts_and_other_apps() {
        let source = tempfile::tempdir().unwrap();
        let from = DeviceStore::at(source.path());
        write_state(&from, stacked());
        let bytes = export(&db_with(&["a", "b"]), &from).unwrap();

        let target = tempfile::tempdir().unwrap();
        let store = DeviceStore::at(target.path());
        write_state(
            &store,
            json!({"mode": "direct", "attached": true,
                   "contract": {"version": 1, "key": "mine", "exclusive": {}},
                   "stack": {"members": ["z"], "keys": {"z": "z"}}}),
        );
        import(parse(&bytes).unwrap(), &store).unwrap();
        let claude = read_claude(&store);
        assert_eq!(claude["mode"], "proxy");
        assert_eq!(claude["proxy_route"], "a");
        assert_eq!(claude["contract"]["key"], "mine");
        assert_eq!(claude["stack"]["members"], json!(["a", "b"]));
        assert_eq!(claude["stack"]["keys"], json!({"one": "a", "two": "b"}));
        assert_eq!(claude["stack"]["role_bindings"]["opus"]["providerId"], "b");
        let all: Value =
            serde_json::from_slice(&std::fs::read(store.state_path()).unwrap()).unwrap();
        assert_eq!(all["apps"]["codex"]["mode"], "direct");
    }

    #[test]
    fn malformed_unknown_or_dangling_files_are_refused() {
        assert!(parse(b"not json").is_err());
        assert!(parse(br#"{"format":"other","version":1,"apps":{}}"#).is_err());
        assert!(parse(br#"{"format":"cc-switch-mode-state","version":2,"apps":{}}"#).is_err());
        let known = HashSet::from(["a".to_string()]);
        for stack in [
            json!({"members": ["b"]}),
            json!({"keys": {"k": "b"}}),
            json!({"role_bindings": {"opus": {"providerId": "b", "modelId": "m"}}}),
            json!({"members": "a"}),
        ] {
            let body = json!({"format": FORMAT, "version": 1, "apps": {"claude": {
                "mode": "proxy", "proxy_route": "a", "stack": stack}}});
            let file = parse(body.to_string().as_bytes()).unwrap();
            assert!(validate(&file, &known).is_err(), "{body}");
        }
    }

    #[test]
    fn the_check_uses_the_providers_of_the_snapshot() {
        let body = json!({"format": FORMAT, "version": 1, "apps": {"claude": {
            "mode": "proxy", "proxy_route": "a", "stack": {"enabled": true, "members": ["a"]}}}});
        let file = parse(body.to_string().as_bytes()).unwrap();
        let sql = |ids: &[&str]| db_with(ids).export_sql_string_for_sync().unwrap();
        assert!(check_against_snapshot(&file, sql(&["a"]).as_bytes()).is_ok());
        assert!(check_against_snapshot(&file, sql(&["b"]).as_bytes()).is_err());
    }
}
