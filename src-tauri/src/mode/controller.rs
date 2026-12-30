//! Claude Code 的代理契约（从桌面版 `mode/controller.rs` 移植的纯计算部分）。
//!
//! 桌面版的控制器还负责启动、退出和各应用的写入；CLI 里这些归 `services::proxy`
//! （`services/proxy/stack.rs`），这里只算「该写什么」。

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::live::project::claude::{proxy_projection, ClaudeProjection, ProxyAuth, StackRoleModel};
use crate::provider::Provider;

use super::contract;
use super::stack::{self, StackModel};
use super::state::Contract;

pub(crate) fn claude_proxy_auth(provider: &Provider) -> ProxyAuth {
    if provider.uses_managed_account_auth() {
        ProxyAuth::Managed {
            auth_token: !provider.is_github_copilot() || !provider.claude_uses_api_key_field(),
        }
    } else {
        ProxyAuth::AuthToken
    }
}

/// `stack` 是发布的 Stack 模型；`stack_roles` 是四档解析后的有效目标，未绑定的档位
/// 用默认那家的模型（见 [`stack::claude_tier_defaults`]）。`others` 是其余
/// 发布模型的成员，它们的兼容开关按 [`with_member_switches`] 并进契约。
pub(crate) fn claude_contract(
    route: &Provider,
    proxy_url: &str,
    stack: &[StackModel],
    stack_roles: &BTreeMap<&str, StackModel>,
    others: &[&Provider],
) -> (ClaudeProjection, Contract) {
    let role_models: BTreeMap<_, _> = stack_roles
        .iter()
        .map(|(role, model)| {
            (
                *role,
                StackRoleModel {
                    id: &model.id,
                    name: &model.name,
                },
            )
        })
        .collect();
    let mut projection = proxy_projection(
        &ClaudeProjection::of(&route.settings_config),
        &route.name,
        proxy_url,
        claude_proxy_auth(route),
        (!stack_roles.is_empty()).then_some(&role_models),
    );
    with_stack_models(&mut projection, stack, stack_roles);
    if !stack.is_empty() {
        let others: Vec<_> = others
            .iter()
            .map(|provider| ClaudeProjection::of(&provider.settings_config).exclusive)
            .collect();
        with_member_switches(&mut projection.exclusive, &others);
    }
    let contract = contract::claude(&projection);
    (projection, contract)
}

const CLAUDE_MAX_CONTEXT_ENV: &str = "CLAUDE_CODE_MAX_CONTEXT_TOKENS";

/// `/model` 选择器的配置（顶层关键字段）。`replaceBuiltInOptions` 让选择器只剩 Default 和
/// 这里列的行：内置的 Opus / Sonnet / Haiku 行可能与聚合模型重复，也会吞掉模型自身的行。
/// 四档别名仍然要写，Default 和 `--model opus` 等调用靠它们。
const CLAUDE_MODEL_PICKER: &str = "modelPicker";

/// 发布了 Stack 模型时：`/model` 换成 Stack 模型列表；`CLAUDE_CODE_MAX_CONTEXT_TOKENS` 改由
/// Stack 模型决定，取非 1M 模型里最小的窗口（等于默认 200K 时不写）。四档别名也写成 Stack id，
/// 同样受 MAX 约束（档位的模型可以不在发布的列表里，一起算）；1M 的 Stack 模型不受 MAX 影响。
/// 没有发布 Stack 模型时契约和原来逐字节一致。
fn with_stack_models(
    projection: &mut ClaudeProjection,
    stack: &[StackModel],
    stack_roles: &BTreeMap<&str, StackModel>,
) {
    if stack.is_empty() {
        return;
    }
    let options: Vec<Value> = stack
        .iter()
        .map(|model| {
            json!({
                "model": model.id,
                "label": model.display_name,
                "description": model.description,
            })
        })
        .collect();
    projection.top.insert(
        CLAUDE_MODEL_PICKER.to_string(),
        json!({ "replaceBuiltInOptions": true, "options": options }),
    );
    projection.exclusive.shift_remove(CLAUDE_MAX_CONTEXT_ENV);
    let smallest = stack
        .iter()
        .chain(stack_roles.values())
        .filter(|model| !model.one_m)
        .map(|model| model.window)
        .min();
    if let Some(window) = smallest.filter(|window| *window != stack::CLAUDE_DEFAULT_WINDOW) {
        projection.exclusive.insert(
            CLAUDE_MAX_CONTEXT_ENV.to_string(),
            Value::String(window.to_string()),
        );
    }
}

/// 关掉某个功能的兼容开关：任何一家要关，契约就关（值取第一个要关的那家的）。上游不支持的
/// 功能开着会让那家每个请求都报错，关掉对别家只是少一个功能。
const CLAUDE_STACK_ANY_MEMBER_SWITCHES: &[&str] = &[
    "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
    "CLAUDE_CODE_DISABLE_ARTIFACT",
    "CLAUDE_CODE_AUTO_MODE_SERVER",
    // Claude Code 2.1.304 起默认开，不写等于开：要关的那家写的 "false" 必须传出去。
    "ENABLE_TOOL_SEARCH",
];

/// 上面这些里写成「关」才是关掉功能的；其余是 `DISABLE_*`，写成「开」才是关掉。
const CLAUDE_STACK_OFF_WHEN_FALSE: &[&str] =
    &["CLAUDE_CODE_AUTO_MODE_SERVER", "ENABLE_TOOL_SEARCH"];

/// 打开某个功能的兼容开关（经网关时默认关）：每一家都开了才开，有一家没开就去掉。
const CLAUDE_STACK_ALL_MEMBER_SWITCHES: &[&str] = &[
    "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
    "CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING",
];

/// 环境变量当开关读：`1` / `true` / `yes` / `on` 为开，`0` / `false` / `no` / `off` / 空为关。
fn env_switch_on(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(on) => Some(*on),
        Value::Number(number) => number.as_f64().map(|n| n != 0.0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// 这一家要的是关掉功能的那一边（见 [`CLAUDE_STACK_OFF_WHEN_FALSE`]）。
fn asks_to_turn_off(key: &str, value: &Value) -> bool {
    let on = env_switch_on(value);
    if CLAUDE_STACK_OFF_WHEN_FALSE.contains(&key) {
        on == Some(false)
    } else {
        on == Some(true)
    }
}

/// Stack 模式下其余成员的兼容开关。Claude Code 只有一份 `settings.json`，这些开关在客户端发
/// 请求时生效、代理补不上，只写默认那家的话，选中别家的模型就带着那家不支持的功能出去。按
/// 开关的性质合并（[`CLAUDE_STACK_ANY_MEMBER_SWITCHES`]、[`CLAUDE_STACK_ALL_MEMBER_SWITCHES`]）；
/// `CLAUDE_CODE_EXTRA_BODY`、关思考这类和窗口类的仍只跟默认那家（窗口由 Stack 模型决定）。
fn with_member_switches(
    exclusive: &mut serde_json::Map<String, Value>,
    others: &[serde_json::Map<String, Value>],
) {
    if others.is_empty() {
        return;
    }
    for key in CLAUDE_STACK_ANY_MEMBER_SWITCHES {
        if exclusive
            .get(*key)
            .is_some_and(|value| asks_to_turn_off(key, value))
        {
            continue;
        }
        if let Some(value) = others
            .iter()
            .filter_map(|member| member.get(*key))
            .find(|value| asks_to_turn_off(key, value))
        {
            exclusive.insert(key.to_string(), value.clone());
        }
    }
    for key in CLAUDE_STACK_ALL_MEMBER_SWITCHES {
        let everyone_on = others
            .iter()
            .all(|member| member.get(*key).and_then(env_switch_on).unwrap_or(false));
        if !everyone_on {
            exclusive.shift_remove(*key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn assert_env_str(env: &Map<String, Value>, key: &str, expected: Option<&str>) {
        assert_eq!(env.get(key).and_then(Value::as_str), expected, "{key}");
    }

    fn stack_member(id: &str, env: Value) -> Provider {
        Provider::with_id(id.to_string(), id.to_string(), json!({ "env": env }), None)
    }

    /// Stack 模式下的契约独有字段：`route` 是默认那家，`others` 是其余发布模型的成员。
    fn stack_exclusive(route: &Provider, others: &[&Provider]) -> Map<String, Value> {
        let stack: Vec<StackModel> = std::iter::once(route)
            .chain(others.iter().copied())
            .flat_map(|provider| stack::claude_models(&provider.id, provider))
            .collect();
        let roles = stack
            .first()
            .map(|model| {
                stack::CLAUDE_ROLES
                    .into_iter()
                    .map(|role| (role, model.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let (projection, contract) =
            claude_contract(route, "http://127.0.0.1:15721", &stack, &roles, others);
        assert_eq!(contract.exclusive, projection.exclusive);
        projection.exclusive
    }

    #[test]
    fn stack_turns_off_a_feature_when_any_member_needs_it_off() {
        let route = stack_member("kimi", json!({ "ANTHROPIC_MODEL": "kimi-k3" }));
        let atlas = stack_member(
            "atlas",
            json!({
                "ANTHROPIC_MODEL": "sonnet-5",
                "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS": "1",
                "CLAUDE_CODE_AUTO_MODE_SERVER": "0",
                "CLAUDE_CODE_EXTRA_BODY": "{\"x\":1}",
                "CLAUDE_CODE_DISABLE_THINKING": "1"
            }),
        );
        let exclusive = stack_exclusive(&route, &[&atlas]);

        assert_env_str(
            &exclusive,
            "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
            Some("1"),
        );
        assert_env_str(&exclusive, "CLAUDE_CODE_AUTO_MODE_SERVER", Some("0"));
        // 请求体附加、关思考只跟默认那家，不并进来。
        assert_env_str(&exclusive, "CLAUDE_CODE_EXTRA_BODY", None);
        assert_env_str(&exclusive, "CLAUDE_CODE_DISABLE_THINKING", None);
    }

    #[test]
    fn stack_does_not_take_a_member_switch_that_keeps_the_feature_on() {
        let route = stack_member("kimi", json!({ "ANTHROPIC_MODEL": "kimi-k3" }));
        let other = stack_member(
            "other",
            json!({
                "ANTHROPIC_MODEL": "m",
                "CLAUDE_CODE_AUTO_MODE_SERVER": "1",
                "CLAUDE_CODE_DISABLE_ARTIFACT": "0"
            }),
        );
        let exclusive = stack_exclusive(&route, &[&other]);

        assert_env_str(&exclusive, "CLAUDE_CODE_AUTO_MODE_SERVER", None);
        assert_env_str(&exclusive, "CLAUDE_CODE_DISABLE_ARTIFACT", None);
    }

    #[test]
    fn stack_keeps_a_feature_on_only_when_every_member_turns_it_on() {
        let route = stack_member(
            "eflow",
            json!({ "ANTHROPIC_MODEL": "m-1", "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT": "1" }),
        );
        let with = stack_member(
            "with",
            json!({ "ANTHROPIC_MODEL": "m-2", "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT": "true" }),
        );
        let without = stack_member("without", json!({ "ANTHROPIC_MODEL": "m-3" }));

        assert_env_str(
            &stack_exclusive(&route, &[&with]),
            "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
            Some("1"),
        );
        assert_env_str(
            &stack_exclusive(&route, &[&with, &without]),
            "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
            None,
        );
    }

    /// Tool Search 默认开，不写等于开：有一家写了 "false" 就要写 "false"，不能删键（#9442）。
    #[test]
    fn stack_turns_off_tool_search_when_any_member_does() {
        let off = stack_member(
            "llama",
            json!({ "ANTHROPIC_MODEL": "m-1", "ENABLE_TOOL_SEARCH": "false" }),
        );
        let on = stack_member(
            "eflow",
            json!({ "ANTHROPIC_MODEL": "m-2", "ENABLE_TOOL_SEARCH": "true" }),
        );
        let unset = stack_member("unset", json!({ "ANTHROPIC_MODEL": "m-3" }));
        let tool_search = |route: &Provider, others: &[&Provider], expected: Option<&str>| {
            assert_env_str(
                &stack_exclusive(route, others),
                "ENABLE_TOOL_SEARCH",
                expected,
            );
        };

        // 默认那家要关、别家要关，都算；默认那家写了 "true" 也让步。
        tool_search(&off, &[&unset], Some("false"));
        tool_search(&unset, &[&on, &off], Some("false"));
        tool_search(&on, &[&off], Some("false"));
        // 没有哪家要关：只看默认那家自己写没写。
        tool_search(&on, &[&unset], Some("true"));
        tool_search(&unset, &[&on], None);
    }

    #[test]
    fn route_mode_keeps_only_the_route_switches() {
        let route = stack_member(
            "eflow",
            json!({ "ANTHROPIC_MODEL": "m-1", "ENABLE_TOOL_SEARCH": "true" }),
        );
        let other = stack_member(
            "atlas",
            json!({
                "ANTHROPIC_MODEL": "m-2",
                "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS": "1"
            }),
        );
        // 没有发布 Stack 模型（路由模式）时契约和原来一样，不看别家。
        let (projection, _) = claude_contract(
            &route,
            "http://127.0.0.1:15721",
            &[],
            &BTreeMap::new(),
            &[&other],
        );
        assert_env_str(&projection.exclusive, "ENABLE_TOOL_SEARCH", Some("true"));
        assert_env_str(
            &projection.exclusive,
            "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
            None,
        );
    }
}
