//! Claude Code's stored mode state (`live-state.json`) made real: the managed proxy worker plus
//! the proxy contract in `settings.json`, or the direct provider.
//!
//! While the mode state is in proxy mode this module is the only writer of the live file (see
//! `mode::stack::owns_live`). The order matters: the worker must answer on its address before
//! the file points at it, and the file must leave the proxy before the worker stops.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::{ExternalProxyStatusProbe, ProxyService};
use crate::app_config::AppType;
use crate::error::AppError;
use crate::live::engine::{read_current, DeviceStore, LiveFile};
use crate::live::patch::json::{self as patch_json, JsonPatch};
use crate::live::patch::KeyPath;
use crate::live::project::claude::{direct_patch, ClaudeProjection};
use crate::mode::controller::claude_contract;
use crate::mode::operation::{self, AppWrite, FileChange};
use crate::mode::stack::{self, StackModel};
use crate::mode::state::{self, op, Contract, Mode, ModeState, PendingTarget, StackState};
use crate::provider::Provider;

const APP: &str = "claude";
const LOOPBACK: &str = "127.0.0.1";

/// Top-level keys Claude Code itself writes when the user picks a model (`/model`, `/advisor`).
/// They are cleared when the contract changes, as on desktop, but never count as drift.
const USER_CHOICES: [&str; 3] = ["model", "advisorModel", "fallbackModel"];

#[derive(Debug, Serialize)]
pub struct StackMemberView {
    pub id: String,
    pub name: String,
    pub key: String,
}

#[derive(Debug, Serialize)]
pub struct StackModelView {
    pub id: String,
    pub display_name: String,
}

/// `proxy stack show --json`. Holds no credentials.
#[derive(Debug, Serialize)]
pub struct StackView {
    pub app: &'static str,
    pub mode: Mode,
    pub enabled: bool,
    pub route: Option<String>,
    pub members: Vec<StackMemberView>,
    pub models: Vec<StackModelView>,
    /// Which model each Claude Code tier starts with.
    pub tiers: BTreeMap<&'static str, String>,
    pub base_url: String,
    pub daemon_running: bool,
    pub live_matches: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackApplied {
    pub mode: Mode,
    /// `settings.json` was rewritten.
    pub changed: bool,
}

/// What `settings.json` should become.
struct LivePlan {
    patch: JsonPatch,
    contract: Option<Contract>,
}

/// Members, published models and the model of each tier.
type StackModels = (
    Vec<stack::Member>,
    Vec<StackModel>,
    BTreeMap<&'static str, StackModel>,
);

fn text(error: AppError) -> String {
    error.to_string()
}

fn settings_file() -> LiveFile {
    LiveFile::private(crate::config::get_claude_settings_path())
}

fn read_settings() -> Result<Value, AppError> {
    let file = settings_file();
    let bytes = read_current(&file.path)?;
    Ok(patch_json::parse(&file.path, bytes.as_deref())?.0)
}

fn mode_of(mode: &ModeState) -> Mode {
    if mode.is_proxy() {
        Mode::Proxy
    } else {
        Mode::Direct
    }
}

fn without_user_choices(mut doc: Value) -> Value {
    if let Some(root) = doc.as_object_mut() {
        for key in USER_CHOICES {
            root.shift_remove(key);
        }
    }
    doc
}

/// Applying `patch` to `live` would change nothing but the user's own model choice.
fn is_applied(live: &Value, patch: &JsonPatch) -> Result<bool, AppError> {
    let mut after = live.clone();
    patch.apply_to(Path::new("settings.json"), &mut after)?;
    Ok(without_user_choices(after) == without_user_choices(live.clone()))
}

/// Serializes `apply`, `enable`, `disable` and `set` across processes. The shared mutation guard
/// cannot be held for the whole run: the daemon takes it while it starts the worker.
fn lock_apply() -> Result<std::fs::File, String> {
    let path = crate::config::get_app_config_dir().join("stack-apply.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("open {} failed: {error}", path.display()))?;
    file.lock()
        .map_err(|error| format!("lock {} failed: {error}", path.display()))?;
    Ok(file)
}

impl ProxyService {
    fn claude_mode() -> Result<(ModeState, StackState), AppError> {
        let store = DeviceStore::for_device();
        Ok((state::mode_state(&store, APP)?, state::stack(&store, APP)?))
    }

    /// A provider the proxy can route to. The official account keeps its own login.
    fn routable_claude_row(&self, id: &str) -> Result<Provider, AppError> {
        let provider = self
            .db
            .get_provider_by_id(id, APP)?
            .ok_or_else(|| AppError::Message(format!("Claude provider does not exist: {id}")))?;
        if provider.category.as_deref() == Some("official") {
            return Err(AppError::Message(format!(
                "the official Claude account cannot be used in stack mode: {id}"
            )));
        }
        Ok(provider)
    }

    /// The provider the client uses without the proxy. Rows imported while a placeholder was
    /// live would keep pointing at the proxy, so they do not count.
    fn direct_claude_row(&self) -> Result<Option<Provider>, AppError> {
        let row = self
            .current_provider_for_app(&AppType::Claude)
            .map_err(AppError::Message)?;
        Ok(row.filter(|row| {
            !Self::live_has_proxy_placeholder_for_app(&AppType::Claude, &row.settings_config)
        }))
    }

    /// Provider-specific switches now in the live file, to be removed when they change.
    fn live_owner(&self, mode: &ModeState) -> Result<Option<ClaudeProjection>, AppError> {
        if let (true, Some(contract)) = (mode.attached, &mode.contract) {
            return Ok(Some(ClaudeProjection {
                exclusive: contract.exclusive.clone(),
                ..ClaudeProjection::default()
            }));
        }
        let row = match mode.proxy_route.as_deref().filter(|_| mode.attached) {
            Some(route) => self.db.get_provider_by_id(route, APP)?,
            None => self.direct_claude_row()?,
        };
        Ok(row.map(|row| ClaudeProjection::of(&row.settings_config)))
    }

    fn stack_models(&self, mode: &ModeState, stack: &StackState) -> Result<StackModels, AppError> {
        let members = stack::published_members(&self.db, stack, mode.proxy_route.as_deref())?;
        let published = stack::claude_published(&members);
        let (tiers, invalid) = stack::claude_role_models(&members, &stack.role_bindings);
        if !invalid.is_empty() {
            log::warn!(
                "stack tier bindings without a published model, using defaults: {invalid:?}"
            );
        }
        Ok((members, published, tiers))
    }

    fn proxy_plan(
        &self,
        mode: &ModeState,
        stack: &StackState,
        base_url: &str,
    ) -> Result<LivePlan, AppError> {
        let route = mode.proxy_route.as_deref().ok_or_else(|| {
            AppError::Message("no route provider is stored; use `proxy stack set --route`".into())
        })?;
        let route = self.routable_claude_row(route)?;
        let (members, published, tiers) = self.stack_models(mode, stack)?;
        let others: Vec<&Provider> = members
            .iter()
            .filter(|member| !member.route)
            .map(|member| &member.provider)
            .collect();
        let (projection, contract) = claude_contract(&route, base_url, &published, &tiers, &others);
        Ok(LivePlan {
            patch: direct_patch(self.live_owner(mode)?.as_ref(), &projection),
            contract: Some(contract),
        })
    }

    fn direct_plan(&self, mode: &ModeState) -> Result<LivePlan, AppError> {
        let target = self
            .direct_claude_row()?
            .map(|row| ClaudeProjection::of(&row.settings_config))
            .unwrap_or_default();
        Ok(LivePlan {
            patch: direct_patch(self.live_owner(mode)?.as_ref(), &target),
            contract: None,
        })
    }

    /// Nothing is stored that `apply` could put into the file: no direct provider, and the file
    /// does not point at the proxy.
    fn nothing_to_write(&self, mode: &ModeState) -> Result<bool, AppError> {
        Ok(!mode.attached
            && self.direct_claude_row()?.is_none()
            && !self.detect_takeover_in_live_config_for_app(&AppType::Claude))
    }

    /// Write the file and the mode state in one recoverable operation; do neither when both
    /// already match.
    fn commit_claude_live(
        &self,
        op_name: &str,
        previous: &ModeState,
        mut plan: LivePlan,
        mut target: ModeState,
    ) -> Result<bool, String> {
        let same_contract = match (&previous.contract, &plan.contract) {
            (Some(old), Some(new)) => previous.attached && old.key == new.key,
            _ => false,
        };
        let live = read_settings().map_err(text)?;
        let applied = is_applied(&live, &plan.patch).map_err(text)?;
        target.contract = plan.contract.take();
        if applied && *previous == target {
            // An imported mode state does not update the database flag older code reads.
            operation::mirror_proxy_flag(&self.db, APP, target.is_proxy()).map_err(text)?;
            return Ok(false);
        }
        if same_contract {
            for key in USER_CHOICES {
                if let Some(value) = live.get(key) {
                    let path = KeyPath::root().child(key);
                    plan.patch.set.push((path, value.clone()));
                }
            }
        }
        let changes = [FileChange {
            file: settings_file(),
            patch: &plan.patch,
        }];
        let changes: &[FileChange<'_>] = if applied { &[] } else { &changes };
        let report = AppWrite::begin(&self.db, APP)
            .and_then(|write| write.run(op_name, changes, PendingTarget::mode(target)))
            .map_err(text)?;
        Ok(!report.changed.is_empty())
    }

    fn preferred_claude_port(&self) -> Result<u16, String> {
        self.db.get_app_proxy_preferred_port(APP).map_err(text)
    }

    /// The managed Claude worker's port, when it answers with the token the daemon gave it.
    async fn healthy_claude_worker(&self) -> Option<u16> {
        let session = self.load_persisted_runtime_session_for_app(&AppType::Claude)?;
        if !session.kind.is_managed_external() || session.app_type.as_deref() != Some(APP) {
            return None;
        }
        match Self::probe_external_proxy_status(&session).await {
            ExternalProxyStatusProbe::Matched(_) => Some(session.port),
            _ => None,
        }
    }

    async fn claude_base_url(&self) -> Result<String, String> {
        let port = match self.preferred_claude_port()? {
            0 => self.healthy_claude_worker().await.unwrap_or(0),
            port => port,
        };
        Ok(format!("http://{LOOPBACK}:{port}"))
    }

    /// Start, replace or keep the worker, and return only once it answers on its port.
    async fn ensure_claude_worker(&self, route: &str) -> Result<(), String> {
        #[cfg(unix)]
        crate::daemon::replace_outdated(&Self::resolve_managed_proxy_executable()?)?;

        let port = self.preferred_claude_port()?;
        let worker_alive = self
            .load_persisted_runtime_session_for_app(&AppType::Claude)
            .is_some_and(|session| Self::is_process_alive(session.pid));
        if port != 0 && !worker_alive {
            std::net::TcpListener::bind((LOOPBACK, port)).map_err(|error| {
                format!("the proxy cannot listen on {LOOPBACK}:{port}: {error}")
            })?;
        }

        let info = self.daemon_ensure_worker(APP, Some(route)).await?;
        if port != 0 && info.port != port {
            // The server falls back to a random port when its own is taken. A client
            // configuration that changes with every restart is worse than an error.
            let _ = self.daemon_drop_takeover(APP).await;
            return Err(format!(
                "the proxy cannot listen on {LOOPBACK}:{port}: the port is in use"
            ));
        }
        for _ in 0..20 {
            if self.healthy_claude_worker().await == Some(info.port) {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Err("the proxy worker did not become healthy".to_string())
    }

    /// Rows of an older takeover. A leftover backup would later overwrite the live file.
    async fn drop_legacy_takeover_rows(&self) -> Result<(), String> {
        if self.db.get_live_backup(APP).await.map_err(text)?.is_some() {
            self.db.delete_live_backup(APP).await.map_err(text)?;
        }
        self.delete_failover_live_snapshots_for_app(&AppType::Claude)
            .await
    }

    async fn apply_proxy(&self) -> Result<bool, String> {
        let (mode, stack) = Self::claude_mode().map_err(text)?;
        // Report a broken state before any process is started.
        self.proxy_plan(&mode, &stack, "").map_err(text)?;
        read_settings().map_err(text)?;
        self.ensure_claude_worker(mode.proxy_route.as_deref().unwrap_or_default())
            .await?;
        let _guard = crate::services::state_coordination::acquire_restore_mutation_guard().await?;
        self.write_claude_contract().await
    }

    /// Bring the live file in line with the stored state. The worker is up and the caller holds
    /// the state mutation guard.
    async fn write_claude_contract(&self) -> Result<bool, String> {
        let base_url = self.claude_base_url().await?;
        let (mode, stack) = Self::claude_mode().map_err(text)?;
        if !mode.is_proxy() {
            return Err("the mode state changed meanwhile; run the command again".to_string());
        }
        let plan = self.proxy_plan(&mode, &stack, &base_url).map_err(text)?;
        let target = ModeState {
            attached: true,
            ..mode.clone()
        };
        let op_name = if mode.attached { op::ROUTE } else { op::ENTER };
        let changed = self.commit_claude_live(op_name, &mode, plan, target)?;
        self.drop_legacy_takeover_rows().await?;
        Ok(changed)
    }

    /// A provider row was edited in stack mode. Without a worker the file stays as it is until
    /// the next `apply`.
    pub(super) async fn refresh_claude_contract(&self) -> Result<(), String> {
        if self.healthy_claude_worker().await.is_some() {
            self.write_claude_contract().await?;
        }
        Ok(())
    }

    async fn apply_direct(&self) -> Result<bool, String> {
        let changed = {
            let _guard =
                crate::services::state_coordination::acquire_restore_mutation_guard().await?;
            let (mode, _) = Self::claude_mode().map_err(text)?;
            if mode.mode.is_none() && self.db.get_proxy_flags_sync(APP).0 {
                // No mode state was ever stored here: a route enabled with `proxy enable`
                // belongs to the user.
                return Ok(false);
            }
            let target = ModeState {
                mode: mode.mode.map(|_| Mode::Direct),
                attached: false,
                contract: None,
                ..mode.clone()
            };
            let changed = if mode == target && self.nothing_to_write(&mode).map_err(text)? {
                false
            } else {
                let plan = self.direct_plan(&mode).map_err(text)?;
                self.commit_claude_live(op::EXIT, &mode, plan, target)?
            };
            self.drop_legacy_takeover_rows().await?;
            changed
        };
        if self
            .load_persisted_runtime_session_for_app(&AppType::Claude)
            .is_some_and(|session| session.kind.is_managed_external())
        {
            self.daemon_drop_takeover(APP).await?;
        }
        Ok(changed)
    }

    /// Make this machine match the stored mode state. On error `settings.json` is unchanged.
    pub async fn stack_apply(&self) -> Result<StackApplied, String> {
        let _lock = lock_apply()?;
        self.stack_apply_locked().await
    }

    async fn stack_apply_locked(&self) -> Result<StackApplied, String> {
        operation::settle(&self.db, APP).map_err(text)?;
        let (mode, _) = Self::claude_mode().map_err(text)?;
        let changed = if mode.is_proxy() {
            self.apply_proxy().await?
        } else {
            self.apply_direct().await?
        };
        Ok(StackApplied {
            mode: mode_of(&mode),
            changed,
        })
    }

    /// Store a new state and apply it. If that fails before the file was touched, the previous
    /// state comes back.
    async fn store_and_apply(
        &self,
        mode: ModeState,
        stack: StackState,
    ) -> Result<StackApplied, String> {
        let (old_mode, old_stack) = Self::claude_mode().map_err(text)?;
        self.store_state(mode, stack)?;
        let result = self.stack_apply_locked().await;
        if result.is_err() && !operation::has_pending(APP) {
            self.store_state(old_mode, old_stack)?;
        }
        result
    }

    fn store_state(&self, mode: ModeState, stack: StackState) -> Result<(), String> {
        let target = PendingTarget {
            state: Some(mode),
            stack: Some(stack),
            ..PendingTarget::default()
        };
        operation::commit_target(&self.db, &DeviceStore::for_device(), APP, &target).map_err(text)
    }

    /// Enter stack mode with the stored route, or the current provider when there is none.
    pub async fn stack_enable(&self) -> Result<StackApplied, String> {
        let _lock = lock_apply()?;
        operation::settle(&self.db, APP).map_err(text)?;
        let (mut mode, mut stack) = Self::claude_mode().map_err(text)?;
        let route = match mode.proxy_route.clone() {
            Some(route) => route,
            None => {
                self.direct_claude_row()
                    .map_err(text)?
                    .ok_or("no route provider; use `proxy stack set --route <id>` first")?
                    .id
            }
        };
        self.add_stack_member(&mut stack, &route).map_err(text)?;
        stack.enabled = true;
        mode.mode = Some(Mode::Proxy);
        mode.proxy_route = Some(route);
        self.store_and_apply(mode, stack).await
    }

    /// Leave proxy mode: the current provider is written directly and the worker stops. Members
    /// and keys stay for the next time.
    pub async fn stack_disable(&self) -> Result<StackApplied, String> {
        let _lock = lock_apply()?;
        operation::settle(&self.db, APP).map_err(text)?;
        let (mut mode, stack) = Self::claude_mode().map_err(text)?;
        mode.mode = Some(Mode::Direct);
        self.store_and_apply(mode, stack).await
    }

    fn add_stack_member(&self, stack: &mut StackState, id: &str) -> Result<(), AppError> {
        let provider = self.routable_claude_row(id)?;
        stack::allocate_key(stack, &provider);
        if !stack.is_member(id) {
            stack.members.push(id.to_string());
        }
        Ok(())
    }

    /// Store the route and the member list; `None` when the machine is in direct mode and
    /// nothing had to be applied. The route provider is always a member; an empty `members`
    /// keeps the list.
    pub async fn stack_set(
        &self,
        route: Option<String>,
        members: Vec<String>,
    ) -> Result<Option<StackApplied>, String> {
        let _lock = lock_apply()?;
        operation::settle(&self.db, APP).map_err(text)?;
        let (mut mode, mut stack) = Self::claude_mode().map_err(text)?;
        if route.is_some() {
            mode.proxy_route = route;
        }
        if !members.is_empty() {
            stack.members.clear();
        }
        for id in members.iter().chain(mode.proxy_route.iter()) {
            self.add_stack_member(&mut stack, id).map_err(text)?;
        }
        if mode.is_proxy() {
            return self.store_and_apply(mode, stack).await.map(Some);
        }
        self.store_state(mode, stack)?;
        Ok(None)
    }

    fn claude_live_matches(
        &self,
        mode: &ModeState,
        stack: &StackState,
        base_url: &str,
    ) -> Result<bool, AppError> {
        let plan = if mode.is_proxy() {
            self.proxy_plan(mode, stack, base_url)?
        } else if self.nothing_to_write(mode)? {
            return Ok(true);
        } else {
            self.direct_plan(mode)?
        };
        Ok(mode.attached == mode.is_proxy() && is_applied(&read_settings()?, &plan.patch)?)
    }

    pub async fn stack_view(&self) -> Result<StackView, String> {
        let (mode, stack) = Self::claude_mode().map_err(text)?;
        let base_url = self.claude_base_url().await?;
        let (mut models, mut tiers) = (Vec::new(), BTreeMap::new());
        if mode.is_proxy() {
            let (_, published, roles) = self.stack_models(&mode, &stack).map_err(text)?;
            models = published
                .into_iter()
                .map(|model| StackModelView {
                    id: model.id,
                    display_name: model.display_name,
                })
                .collect();
            tiers = roles
                .into_iter()
                .map(|(role, model)| (role, model.id))
                .collect();
        }
        let live_matches = self
            .claude_live_matches(&mode, &stack, &base_url)
            .unwrap_or_else(|error| {
                log::warn!("cannot compare the Claude settings: {error}");
                false
            });
        let members = stack::members(&self.db, &stack, mode.proxy_route.as_deref())
            .map_err(text)?
            .into_iter()
            .map(|member| StackMemberView {
                id: member.provider.id,
                name: member.provider.name,
                key: member.key,
            })
            .collect();
        Ok(StackView {
            app: APP,
            mode: mode_of(&mode),
            enabled: stack.enabled,
            route: mode.proxy_route.clone(),
            members,
            models,
            tiers,
            daemon_running: self.healthy_claude_worker().await.is_some(),
            base_url,
            live_matches,
        })
    }
}
