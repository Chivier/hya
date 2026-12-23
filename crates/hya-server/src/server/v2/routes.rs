//! HTTP route registration and admission.
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post, put};

#[cfg(feature = "relay")]
use super::remote;
use super::{bus, catalog, convert, core, extra, logins, mcp, settings, updates};
use crate::server::{AppState, SharedState, admission};

// Erase the function type before Axum builds its service stack. Each endpoint
// still uses its original extractors, rejection handling and boxed response.
type Reply = futures::future::BoxFuture<'static, Response>;

#[derive(Clone, Copy)]
struct Endpoint(fn(Request, SharedState) -> Reply);

impl axum::handler::Handler<(), SharedState> for Endpoint {
    type Future = Reply;
    fn call(self, req: Request, state: SharedState) -> Reply {
        (self.0)(req, state)
    }
}

// Preserve the exact management routes in local-only builds. Local clients
// get a capability error and requests from other origins remain forbidden.
#[cfg(not(feature = "relay"))]
async fn unavailable(req: Request) -> super::V2Error {
    match super::access::require_local_owner(req.extensions(), req.headers()) {
        Ok(()) => super::V2Error::failed_precondition("relay transport is disabled"),
        Err(e) => e,
    }
}

macro_rules! routes {
    (@arg remote_access, $verb:ident, $handler:expr) => {{
        #[cfg(feature = "relay")]
        let endpoint = routes!(@arg $verb, $handler);
        #[cfg(not(feature = "relay"))]
        let endpoint = routes!(@arg $verb, unavailable);
        endpoint
    }};
    (@arg $group:ident, $verb:ident, $handler:expr) => { routes!(@arg $verb, $handler) };
    (@arg layer, $layer:expr) => { $layer };
    (@arg merge, $router:expr) => { $router };
    (@arg $verb:ident, $handler:expr) => {
        Endpoint(|req, state| axum::handler::Handler::call($handler, req, state))
    };
    ($($group:ident { $($p:expr => $m:ident($h:path)$(.$v:ident($a:expr))*;)+ })+) => {{
        $(
            fn $group(mut r: Router<SharedState>) -> Router<SharedState> {
                $(r = r.route($p, $m(routes!(@arg $group, $m, $h))$(.$v(routes!(@arg $group, $v, $a)))*);)+
                r
            }
        )+
        let mut r = Router::new();
        $(r = $group(r);)+
        r
    }};
}

async fn admit_http(State(app): State<AppState>, mut req: Request, next: Next) -> Response {
    if let Err(err) = admission::admit(&app.hosts, req.headers(), req.uri(), req.extensions())
        .and_then(|()| admission::removed_directory_header(req.headers()))
    {
        return err.into_response();
    }
    req.extensions_mut().insert(app.handlers.clone());
    #[cfg(feature = "relay")]
    return remote::guard(&app.state, req, next).await;
    #[cfg(not(feature = "relay"))]
    next.run(req).await
}

/// Build the full HTTP app: `/v2` routes behind the Host/browser admission guard.
pub fn router(state: AppState) -> Router {
    routes()
        .with_state(state.server_state())
        .layer(from_fn_with_state(state, admit_http))
}

fn routes() -> Router<SharedState> {
    fn any_b(h: Endpoint) -> MethodRouter<SharedState> {
        get(h).post(h).put(h).patch(h).delete(h)
    }
    use {catalog as cat, convert as ev, extra as ex};
    // Axum selects a static path before dispatching the method. Both names
    // remain valid provider IDs for PUT and DELETE.
    fn auth_methods(id: &'static str) -> MethodRouter<SharedState> {
        put(move |st, body| cat::set_provider_auth(st, axum::extract::Path(id.to_owned()), body))
            .delete(move |st| cat::remove_provider_auth(st, axum::extract::Path(id.to_owned())))
    }
    routes! {
        system {
            "/v2/health" => get(core::health);
            "/v2/location" => get(core::location);
            "/v2/server:reload" => post(core::reload_server);
            "/v2/system/update/check" => get(updates::check_update);
            "/v2/system/update:apply" => post(updates::apply_update);
            "/v2/system/update:rollback" => post(updates::rollback_update);
            "/v2/config" => get(core::get_config).patch(core::update_config);
            "/v2/settings" => get(settings::get_settings).patch(settings::update_settings);
            "/v2/bootstrap" => get(core::bootstrap);
            "/v2/tui-hydrate" => post(core::hydrate_tui);
            "/v2/logs" => post(core::ingest_log);
        }
        projects {
            "/v2/projects" => get(core::list_projects).post(core::create_project);
            "/v2/projects/trust" => get(core::get_project_trust).put(core::set_project_trust);
            "/v2/projects/current" => get(core::current_project);
            "/v2/projects/resolve" => get(core::resolve_project);
            "/v2/projects/ensure" => post(core::ensure_project);
            "/v2/projects/{project}" => get(core::get_project).patch(core::update_project).delete(core::delete_project);
            "/v2/projects/{project}/directories" => get(core::list_project_directories);
            "/v2/projects/{project}/init-git" => post(core::init_project_git);
            "/v2/vcs" => get(core::get_vcs_status);
            "/v2/vcs/diff" => get(core::get_vcs_diff);
            "/v2/vcs/apply" => post(core::apply_patch);
        }
        sessions {
            "/v2/sessions" => get(core::list_sessions).post(core::create_session);
            "/v2/sessions/{id}" => get(core::get_session).patch(core::update_session).delete(core::delete_session);
            "/v2/sessions/{id}/fork" => post(core::fork_session);
            "/v2/sessions/{id}/compact" => post(core::compact_session);
            "/v2/sessions/{id}/reload" => post(core::reload_session);
            "/v2/sessions/{id}/refresh-context" => post(core::refresh_session_context);
            "/v2/sessions/{id}/revert" => post(core::revert_session);
            "/v2/sessions/{id}/turns" => post(core::create_turn).layer(DefaultBodyLimit::max(crate::server::MAX_TURN_REQUEST_BYTES));
            "/v2/sessions/{id}/turns/{turn}" => get(core::get_turn);
            "/v2/sessions/{id}/turns/{turn}/wait" => post(core::wait_turn);
            "/v2/sessions/{id}/turns/{turn}/cancel" => post(core::cancel_turn);
            "/v2/sessions/{id}/turns/{turn}/steer" => post(core::steer_turn).layer(DefaultBodyLimit::max(crate::server::MAX_TURN_REQUEST_BYTES));
            "/v2/sessions/{id}/events" => get(ev::list_events);
            "/v2/sessions/{id}/events/stream" => get(ev::stream_session);
            "/v2/events/stream" => get(ev::stream_global);
        }
        catalog {
            "/v2/agents" => get(cat::list_agents);
            "/v2/models" => get(cat::list_models);
            "/v2/bundles" => get(cat::list_bundles);
            "/v2/bundles:{verb}" => post(cat::bundle_verb);
            "/v2/bundle-registries" => get(cat::list_bundle_registries);
            "/v2/bundle-registries/{name}" => put(cat::add_bundle_registry).delete(cat::remove_bundle_registry);
            "/v2/registry-bundles" => get(cat::search_registry_bundles);
            "/v2/providers" => get(cat::list_providers);
            "/v2/providers/{provider_id}" => get(cat::get_provider).put(cat::upsert_provider).delete(cat::remove_provider);
            "/v2/providers/{provider_id}/refresh" => post(cat::refresh_provider);
            "/v2/providers/{provider_id}/models" => put(cat::set_provider_model).delete(cat::remove_provider_model);
            "/v2/providers/{provider_id}/test" => post(cat::test_provider_model);
            "/v2/commands" => get(cat::list_commands);
            "/v2/skills" => get(cat::list_skills);
            "/v2/tools" => get(cat::list_tools);
            "/v2/permission-modes" => get(cat::list_permission_modes);
            "/v2/tui-extensions" => get(cat::list_tui_extensions);
            "/v2/runtime/schemas" => get(cat::list_runtime_schemas);
            "/v2/permissions/rules" => get(cat::list_saved_rules);
            "/v2/permissions/rules/{rule}" => delete(cat::delete_saved_rule);
        }
        accounts {
            "/v2/auth" => get(cat::list_provider_auth);
            "/v2/auth/provider-types" => get(logins::list_provider_types).merge(auth_methods("provider-types"));
            "/v2/auth/logins" => post(logins::start_provider_login).merge(auth_methods("logins"));
            "/v2/auth/logins/{login_id}" => get(logins::get_provider_login);
            "/v2/auth/logins/{login_id}/answer" => post(logins::answer_provider_login);
            "/v2/auth/logins/{login_id}/cancel" => post(logins::cancel_provider_login);
            "/v2/auth/{provider_id}" => put(cat::set_provider_auth).delete(cat::remove_provider_auth);
            "/v2/agent-models" => get(cat::list_agent_models);
            "/v2/agent-models/{agent_id}" => put(cat::set_agent_model);
            "/v2/agent-models/{agent_id}/configuration" => put(cat::save_agent_model_configuration);
            "/v2/model-effort-preferences" => get(cat::list_model_effort_preferences);
            "/v2/model-effort-preferences/{provider_id}/{model_id}" => put(cat::set_model_effort_preference);
            "/v2/agent-efforts/{agent_id}" => put(cat::set_agent_effort);
        }
        interactions {
            "/v2/interactions" => get(ex::list_interactions);
            "/v2/interactions/{id}/respond" => post(ex::respond_interaction);
            "/v2/interactions/{id}/members" => get(ex::list_interaction_members);
            "/v2/permissions/grants" => get(ex::list_session_grants);
            "/v2/permissions/grants/{id}" => delete(ex::revoke_session_grant);
            "/v2/sessions/{id}/messages" => get(ex::list_messages);
            "/v2/sessions/{id}/messages/{message}" => get(ex::get_message);
            "/v2/sessions/{id}/messages/{message}/parts/{part}" => delete(ex::delete_message_part);
            "/v2/sessions/{id}/todo" => get(ex::get_session_todo);
        }
        extensions {
            "/v2/mcp" => get(mcp::mcp_status).post(mcp::mcp_add);
            "/v2/mcp/{name}/connect" => post(mcp::mcp_connect);
            "/v2/mcp/{name}/disconnect" => post(mcp::mcp_disconnect);
            "/v2/mcp/{name}/auth" => post(mcp::mcp_start_auth).delete(mcp::mcp_remove_auth);
            "/v2/mcp/{name}/auth/complete" => post(mcp::mcp_complete_auth);
            "/v2/mcp/session" => post(mcp::http_open_mcp_session);
            "/v2/bundle-apis" => get(ex::list_bundle_apis);
            "/v2/sessions/{id}/bundles/{bundle}/{*path}" => any_b(ex::invoke_session_bundle);
            "/v2/bundles/{bundle}/api/{*path}" => any_b(ex::invoke_global_bundle);
            "/v2/bus/mounts" => get(bus::list_mounts);
            "/v2/bus/mounts/{*point}" => get(bus::inspect_mount);
            "/v2/bus/conflicts" => get(bus::list_conflicts);
            "/v2/bus/policy" => post(bus::update_mount_policy);
            "/v2/bus/apis/{service}/{*path}" => any_b(bus::invoke_global_logical_api);
            "/v2/sessions/{id}/bus/apis/{service}/{*path}" => any_b(bus::invoke_session_logical_api);
            "/v2/pty/shells" => get(ex::list_shells);
            "/v2/pty" => post(ex::create_pty);
            "/v2/pty/{id}" => get(ex::get_pty).put(ex::update_pty).delete(ex::delete_pty);
            "/v2/pty/{id}/connect-token" => post(ex::pty_connect_token);
            "/v2/pty/{id}/connect" => get(ex::pty_connect_ws);
        }
        remote_access {
            "/v2/remote/me" => get(remote::me);
            "/v2/remote/status" => get(remote::status);
            "/v2/remote/diagnose" => post(remote::diagnose);
            "/v2/remote/settings" => put(remote::configure);
            "/v2/remote/unlock/challenge" => post(remote::challenge);
            "/v2/remote/unlock" => post(remote::unlock);
            "/v2/remote/lock" => post(remote::lock);
            "/v2/remote/pairings" => post(remote::pair);
            "/v2/remote/pairings/{id}" => get(remote::pairing).delete(remote::cancel);
            "/v2/remote/pairings/{id}/approve" => post(remote::approve);
            "/v2/remote/devices" => get(remote::devices);
            "/v2/remote/grants/{id}" => patch(remote::update).delete(remote::revoke);
            "/v2/remote/devices/{id}" => delete(remote::revoke_device);
            "/v2/remote/revoke-all" => post(remote::revoke_all);
            "/v2/relay/connect" => post(remote::relay_connect);
            "/v2/relay/disconnect" => post(remote::relay_disconnect);
            "/v2/relay/status" => get(remote::relay_status);
            "/v2/relay/link" => get(remote::relay_link);
            "/v2/relay/rotate" => post(remote::relay_rotate);
        }
        acp_routes {
            core::ACP_SESSION_DEFAULTS_PATH => post(core::acp_session_defaults);
        }
    }
}
