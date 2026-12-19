//! Firebat 자체 MCP HTTP server (Phase E, 2026-05-12).
//!
//! 옛 `mcp/internal-server.ts` (Node @modelcontextprotocol/sdk) → Rust axum endpoint 으로 이관.
//! Claude CLI / Codex / Gemini CLI 의 `--mcp-config http://127.0.0.1:<port>/mcp` 가 직접 연결.
//!
//! 프로토콜: JSON-RPC 2.0 over HTTP (MCP "streamable HTTP transport" 표준).
//!  - POST /mcp — JSON-RPC 메시지 수신 + 응답
//!  - GET /mcp — Server-Sent Events (선택적 streaming, 추후 도입)
//!
//! 인증: Bearer token (Vault `system:internal-mcp-token`) — Authorization 헤더 검증.
//!
//! 도구 registry: McpToolRegistry trait 으로 추상화. 호출자가 핸들러 + schema 등록.
//! 초기 핸들러는 ToolManager 의 list/execute 위임 — 추후 sysmod / render_* / pending 등록 확장.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::RwLock;

use firebat_core::managers::ai::sysmod_surface;
use firebat_core::managers::auth::AuthManager;
use firebat_core::managers::conversation::{ConversationManager, SearchHistoryOpts};
use firebat_core::managers::entity::EntityManager;
use firebat_core::managers::episodic::EpisodicManager;
use firebat_core::managers::library::LibraryManager;
use firebat_core::managers::mcp::McpManager;
use firebat_core::managers::media::{MediaManager};
use firebat_core::managers::module::ModuleManager;
use firebat_core::managers::page::PageManager;
use firebat_core::managers::schedule::ScheduleManager;
use firebat_core::managers::secret::SecretManager;
use firebat_core::managers::storage::StorageManager;
use firebat_core::managers::task::{PipelineStep, TaskManager};
use firebat_core::managers::tool::{ToolListFilter, ToolManager};
use firebat_core::utils::conversation_scope;
use firebat_core::utils::sysmod_cache::SysmodCacheAdapter;
// ToolManager / ToolListFilter — 옛 register_render_tools 가 사용했으나 2026-05-14 폐기 후
// 단일 RenderUnifiedHandler 로 통합 → 이 모듈에서는 직접 import 불필요.
use firebat_core::ports::{
    CronScheduleOptions, EntitySearchOpts, EventSearchOpts, FactSearchOpts, IVaultPort,
    ListRecentOpts, SaveEntityInput, SaveEventInput, SaveFactInput, TimelineOpts,
};

/// MCP 도구 등록 항목 — 옛 TS `server.tool(name, description, schema, handler)` 1:1.
pub struct McpTool {
    pub name: String,
    pub description: String,
    /// inputSchema — JSON Schema (Draft 7 호환). 옛 zod schema → JSON Schema 변환.
    pub input_schema: Value,
    /// 핸들러 — args (JSON object) 받아 결과 JSON 반환. Err 면 isError 플래그.
    pub handler: Arc<dyn McpToolHandler>,
}

#[async_trait::async_trait]
pub trait McpToolHandler: Send + Sync {
    async fn call(&self, args: Value) -> Result<Value, String>;

    /// The module this call targets, when it targets one.
    ///
    /// The gates need a module: the discovery ladder is per (module, action), grounding is
    /// declared in a module's config, and approval is read from it at call time. They used to
    /// recover it by string surgery on the tool name — `sysmod_kakao_map` → trim → swap `_` for
    /// `-` → `kakao-map` — which works only while no module has an underscore in its name, and
    /// which has no answer at all once one executor serves every module. The handler already
    /// knows; ask it.
    fn target_module(&self, _args: &Value) -> Option<String> {
        None
    }
}

/// MCP server state — 도구 registry + Vault (internal token) + AuthManager (외부 API token).
pub struct McpServerState {
    pub tools: RwLock<HashMap<String, McpTool>>,
    pub vault: Arc<dyn IVaultPort>,
    /// AuthManager — 외부 사용자 API token 검증. 미설정 시 internal token only 모드.
    pub auth: Option<Arc<AuthManager>>,
    /// ModuleManager — sysmod 활성화 토글 검사 (tools/list 시점 비활성 sysmod 필터).
    /// 미설정 시 list 필터 0 (옛 호환). call-time gate 는 handler 안에서 별도 수행.
    pub module_manager: Option<Arc<ModuleManager>>,
    /// L1 grounding 선언 — **module name** → grounded params (모듈 config 의 `grounding`).
    /// sysmod 등록 시 1회 parse. tools/call 게이트가 사용 (Fact-Provenance Firewall, plan #8-2).
    ///
    /// Keyed by module, not by tool name: a declaration belongs to the module that made it, and
    /// the tool that carries it is a publishing decision that has already changed once.
    /// CLI 자기 홈에 떨어진 이미지의 갤러리 편입 — 도구 인자 치환에 사용(아래 게이트).
    /// 미설정 시 치환 skip(옛 동작).
    pub image_import: Option<Arc<dyn firebat_core::managers::media::IImageImportPort>>,
    /// **Modules** whose input declares an `action` selector. The discovery gate applies
    /// to THESE only — a volunteered `action` arg on a single-action module (stock-lookup)
    /// is not a multi-action call, and its grounding hint says "call directly"
    /// (2026-08-12 실측: the gate rejected the very call the hint prescribed).
    pub action_selectors: RwLock<std::collections::HashSet<String>>,
    /// Modules whose config has been parsed into `grounding` / `action_selectors` / `forms`.
    ///
    /// Those three maps only distinguish "declares nothing" from "declares something"; both gates
    /// read a miss as permission. This set adds the third state — "never read" — so a module the
    /// boot scan did not see (installed since, or named through the executor, which takes its
    /// module from the call) is parsed before it is judged rather than waved through.
    pub known_modules: RwLock<std::collections::HashSet<String>>,
    /// Step-three form material per sysmod tool: `tool_name → (module, ActionForm)`.
    ///
    /// The FC registry has published the typed form since `a6ed5a95`; this path did not, so a CLI
    /// turn saw the thin schema forever no matter how far up the ladder it had walked. Same class
    /// of gap the whole day has been about — a surface that knows less than the server accepts —
    /// and the exact failure mode [[feedback_dual_tool_registry]] names: build it on one transport
    /// and the other drifts in silence.
    pub forms:
        RwLock<HashMap<String, (String, firebat_core::managers::ai::sysmod_surface::ActionForm)>>,
}

impl McpServerState {
    pub fn new(vault: Arc<dyn IVaultPort>) -> Self {
        Self {
            tools: RwLock::new(HashMap::new()),
            vault,
            auth: None,
            module_manager: None,
            image_import: None,
            action_selectors: RwLock::new(std::collections::HashSet::new()),
            forms: RwLock::new(HashMap::new()),
            known_modules: RwLock::new(std::collections::HashSet::new()),
        }
    }

    /// Parse a module's gate declarations if the boot scan never did — see `known_modules`.
    /// Uses the same `build_surface` reader as registration, so the live path and the scanned path
    /// cannot come to different conclusions about the same config.
    pub async fn ensure_module_declarations(&self, module: &str) {
        if self.known_modules.read().await.contains(module) {
            return;
        }
        let Some(mm) = self.module_manager.as_ref() else { return };
        let config = match mm.get_module_config("system", module).await {
            Some(c) => Some(c),
            None => mm.get_module_config("user", module).await,
        };
        // Marked either way — a name with no config is not a module, and re-reading the disk for
        // it on every call would repeat the same miss forever.
        self.known_modules.write().await.insert(module.to_string());
        let Some(config) = config else { return };
        let surface = sysmod_surface::build_surface(module, &config);
        if surface.has_action_selector {
            self.action_selectors
                .write()
                .await
                .insert(module.to_string());
        }
    }

    /// CLI 로컬 이미지 → 갤러리 편입 경로 설정(도구 인자 치환).
    pub fn with_image_import(
        mut self,
        importer: Arc<dyn firebat_core::managers::media::IImageImportPort>,
    ) -> Self {
        self.image_import = Some(importer);
        self
    }

    /// 외부 사용자 API token 검증 활성 — AuthManager 설정.
    pub fn with_auth(mut self, auth: Arc<AuthManager>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// sysmod enabled 토글 검사 — tools/list 시점 비활성 sysmod 필터.
    pub fn with_module_manager(mut self, mm: Arc<ModuleManager>) -> Self {
        self.module_manager = Some(mm);
        self
    }

    pub async fn register(&self, tool: McpTool) {
        self.tools.write().await.insert(tool.name.clone(), tool);
    }
}

/// JSON-RPC 2.0 request 형식.
#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// JSON-RPC 2.0 response — success.
#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    result: Value,
}

/// JSON-RPC 2.0 response — error.
#[derive(Debug, Serialize)]
struct JsonRpcError {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorBody,
}

#[derive(Debug, Serialize)]
struct JsonRpcErrorBody {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

/// MCP "tools/list" 응답 형식.
#[derive(Debug, Serialize)]
struct ToolListItem {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

/// MCP "tools/call" 응답 content 형식.
#[derive(Debug, Serialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    block_type: &'static str,
    text: String,
}

/// 도구 가시성 — `sysmod_<name>` 영역만 enabled 토글 검사. 기타 도구 (render_* / builtin / mcp_*) 는 항상 가시.
/// ModuleManager 미설정 시 가시 (옛 호환).
fn is_tool_visible(state: &Arc<McpServerState>, tool_name: &str) -> bool {
    // spawn_subagent — vault toggle gate (cost safety net, FC effective_tools 필터와 대칭)
    // + hub 세션은 종류 무관 비가시 (sub-agent 는 admin 급 도구 접근으로 돌므로 fan-out 금지;
    //   widget 은 permits_tool 이 어차피 막지만 tenant full_tools 가 뚫는 구멍을 명시 봉쇄).
    if tool_name == "spawn_subagent" {
        let on = state
            .vault
            .get_secret(firebat_core::vault_keys::VK_SYSTEM_SUB_AGENT_ENABLED)
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        return on && !firebat_core::utils::hub_context::is_hub_context_active();
    }
    // Per-module tools left the published list when the executor rung arrived. Their size was the
    // smaller half of it: a module visible in the list can be called without discovering anything,
    // which is the ladder undone at the one place it is supposed to be unskippable.
    //
    // They stay REGISTERED and callable — `tools/call` never consults this function — because
    // cached client tool lists, stored plan steps and cron pipelines all name them. Publication
    // and dispatch are different layers.
    //
    // The enabled toggle and the hub allowlist that used to be decided here are decided at call
    // time by the handler, which is where they always mattered: a hosted client caches this list
    // once, so a toggle flipped afterwards was never going to reach it.
    if tool_name.starts_with("sysmod_") {
        return false;
    }
    true
}

/// hub context 활성 시 도구 호출 args 에 owner/hubOwner/_hubScope/project 주입 — ai.rs FC 주입과 대칭.
/// CLI/hosted 모델은 ai.rs(FC) owner 주입을 우회하므로 MCP 경로에서 강제해야, hub 가 저장하는 자료(메모·엔티티·
/// 페이지 등)가 올바른 hub owner 로 들어가 사이드바(hub owner 조회)에 보인다. 미주입 시 'admin' default 로 새던 버그.
/// override = visitor 가 args 로 다른 owner 를 흘려 admin/타 hub 자료를 건드리지 못하게.
fn inject_hub_owner(args: &mut Value) {
    let Some((inst_id, sid)) = firebat_core::utils::hub_context::active_hub_owner() else {
        return;
    };
    let scope_id = if sid.is_empty() {
        inst_id.clone()
    } else {
        format!("{}:{}", inst_id, sid)
    };
    if let Some(obj) = args.as_object_mut() {
        obj.insert("owner".into(), Value::String(format!("hub:{}", scope_id)));
        obj.insert("hubOwner".into(), Value::String(scope_id.clone()));
        obj.insert("_hubScope".into(), Value::String(scope_id.clone()));
        // project 도 세션 스코프(`hub:<inst>:<sid>`) — owner 와 동일. 옛 `hub:<inst>`(인스턴스)는 같은 위젯 세션끼리 페이지 공유 root.
        obj.insert("project".into(), Value::String(format!("hub:{}", scope_id)));
    }
}

/// hub context 활성 시 permits_tool 정책으로 도구 호출을 차단하는지 — MCP 의 **모든** 핸들러(explicit 포함)에 적용.
/// FC 경로(ai.rs effective_tools 필터)와 동일한 hub_context::permits_tool 단일 정책. 옛 MCP 는 sysmod handler 와
/// auto-sync ProxyHandler 만 가드해서, request_secret(Vault)·network_request 같은 explicit 핸들러가 hub 정책을
/// 우회했다. dispatch 단일 지점 가드로 ③deny·배경실행을 hosted 경로에서도 일관 차단.
fn hub_blocks_tool(name: &str) -> bool {
    firebat_core::utils::hub_context::is_hub_context_active()
        // tenant hub (full_tools) = admin-clone → widget deny-list skipped. Only widget is gated.
        && !firebat_core::utils::hub_context::active_full_tools()
        && !firebat_core::utils::hub_context::permits_tool(
            name,
            &firebat_core::utils::hub_context::active_allowed_sysmods().unwrap_or_default(),
        )
}

/// `?token=` 쿼리 파라미터 — Claude.ai 웹 커스텀 커넥터용. 그 UI 는 URL + OAuth(선택)만 받고
/// 정적 Bearer 헤더 칸이 없어, 토큰을 URL 에 실어야 붙일 수 있다(헤더 방식은 Desktop/IDE/CLI 용).
#[derive(serde::Deserialize)]
pub struct TokenQuery {
    pub token: Option<String>,
}

/// Bearer token 검증 — 두 source 받음 (옛 frontend mcp-internal + mcp-app 통합):
///   1. Vault `system:internal-mcp-token` (옛 internal MCP 토큰 — Frontend / CLI 어댑터)
///   2. AuthManager.validate_api_token (옛 외부 MCP 토큰 — Claude desktop / Cursor 등)
/// 검증 성공 시 검증된 토큰 문자열 반환 — handle_rpc 가 이 토큰으로 hub 컨텍스트를 lookup 해 격리.
/// `query_token` = `?token=` fallback (헤더 우선; Claude.ai 웹 커넥터는 헤더 칸이 없어 URL 로 실음).
/// `(token, is_model_turn)` — the second half says who is calling: the internal LLM token and a
/// hub turn token are a model turn's own tool loop; an API token is an external client. Card
/// creation uses this to tell, at birth, whether a conversation will come to claim the card.
/// The token a request presents — the Bearer header first, else `?token=`.
fn presented_token<'a>(headers: &'a HeaderMap, query_token: Option<&'a str>) -> &'a str {
    let header_token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or("");
    if !header_token.is_empty() {
        header_token
    } else {
        query_token.unwrap_or("").trim()
    }
}

fn verify_token(
    state: &Arc<McpServerState>,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(String, bool), StatusCode> {
    let token = presented_token(headers, query_token);
    if token.is_empty() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // 1. internal token 매칭 (constant-time 비교)
    let stored = state
        .vault
        .get_secret("system:internal-mcp-token")
        .unwrap_or_default();
    if !stored.is_empty() {
        let eq: bool =
            subtle::ConstantTimeEq::ct_eq(token.as_bytes(), stored.as_bytes()).into();
        if eq {
            return Ok((token.to_string(), true));
        }
    }
    // 1.5. hub 턴별 토큰 — ai.rs 가 턴마다 발급·등록한 토큰. 등록돼 있으면 valid(동시 visitor 격리).
    //      handle_rpc 가 이 토큰으로 hub 컨텍스트를 찾아 CURRENT_HUB 에 주입한다.
    if firebat_core::utils::hub_context::is_registered_token(token) {
        return Ok((token.to_string(), true));
    }
    // 1.6. cron 턴별 토큰 — a turn a schedule is running. handle_rpc wraps the request in that
    //      job's cron scope, which is what lets ITS tool calls bypass approval while a chat turn
    //      on the shared internal token, at the same moment, still gets a card.
    if firebat_core::utils::cron_context::job_of_turn_token(token).is_some() {
        return Ok((token.to_string(), true));
    }
    // 2. 외부 사용자 API token 매칭 (AuthManager.validate_api_token).
    if let Some(auth_mgr) = &state.auth {
        if auth_mgr.validate_api_token(token).is_some() {
            return Ok((token.to_string(), false));
        }
    }
    Err(StatusCode::UNAUTHORIZED)
}

/// Tools a module key (`mcpAccess`) reaches — the executor and the schema rung it needs first.
/// Nothing that lists, searches or touches anything outside the modules that declared the key.
const MODULE_KEY_TOOLS: &[&str] = &[sysmod_surface::MODULE_EXEC_TOOL, "get_action_schema"];

/// A presented token that is a module key: `(token, modules it opens)`.
async fn module_key(
    state: &Arc<McpServerState>,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Option<(String, Vec<String>)> {
    let token = presented_token(headers, query_token);
    let mm = state.module_manager.as_ref()?;
    let modules = mm.mcp_key_modules(token).await;
    (!modules.is_empty()).then(|| (token.to_string(), modules))
}

/// Why a module key may not make this call, or `None` when it may.
fn module_key_refusal(name: &str, args: &Value, modules: &[String]) -> Option<String> {
    let module = args.get("module").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    if MODULE_KEY_TOOLS.contains(&name) && modules.iter().any(|m| m == module) {
        return None;
    }
    Some(format!(
        "This key opens {} through {} only.",
        modules.join(", "),
        MODULE_KEY_TOOLS.join(" and ")
    ))
}

/// `scheme://host` the caller reached, from the proxy headers. `None` when there is no forwarded
/// host — then upload addresses stay relative.
fn request_origin(headers: &HeaderMap) -> Option<String> {
    let first = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let host = first("x-forwarded-host")?;
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return None;
    }
    let proto = match first("x-forwarded-proto").as_deref() {
        Some("http") => "http",
        _ => "https",
    };
    Some(format!("{proto}://{host}"))
}

/// Upload addresses a module issued (`data.uploadUrls`) are relative; the caller gets them whole.
fn absolutize_upload_urls(v: &mut Value, origin: &str) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                if k == "uploadUrls" {
                    if let Value::Object(urls) = child {
                        for u in urls.values_mut() {
                            if let Value::String(s) = u {
                                if s.starts_with("/api/upload/") {
                                    *s = format!("{origin}{s}");
                                }
                            }
                        }
                    }
                } else {
                    absolutize_upload_urls(child, origin);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| absolutize_upload_urls(x, origin)),
        _ => {}
    }
}

async fn handle_rpc(
    State(state): State<Arc<McpServerState>>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    // `key_modules` = Some when the caller holds a module key: it sees and calls only those modules.
    let (token, is_turn, key_modules) = match verify_token(&state, &headers, q.token.as_deref()) {
        Ok((t, turn)) => (t, turn, None),
        Err(status) => match module_key(&state, &headers, q.token.as_deref()).await {
            Some((t, modules)) => (t, false, Some(modules)),
            None => {
                return (status, Json(serde_json::json!({"error": "unauthorized"}))).into_response()
            }
        },
    };
    let origin = request_origin(&headers);
    let scope = call_scope(&token, key_modules.is_some());
    if req.jsonrpc != "2.0" {
        return rpc_error(req.id.unwrap_or(Value::Null), -32600, "Invalid Request");
    }

    // hub 턴별 토큰이면 그 컨텍스트를, 아니면 None(admin) 을 이 요청 단위 task-local 에 주입.
    // active_* (inject_hub_owner / hub_blocks_tool / is_tool_visible / SearchLibraryHandler 등)는
    // 전역이 아니라 이 CURRENT_HUB 만 읽으므로 동시 요청이 서로 격리된다.
    //
    // A registered token is not automatically a hub token: the registry also holds **admin** turn
    // tokens, registered purely to carry `token → conversation`. `hub_context::lookup` answers
    // only for the `Hub` variant, so an admin conversation token yields `None` here by
    // construction — no payload to sniff, no ambiguity to fail closed on, and no way for one to
    // reach a consumer as a restricted visitor. The conversation binding is unaffected either way:
    // `tool_scope_key` reads it from the registry directly, not from this task-local.
    let hub_ctx = firebat_core::utils::hub_context::lookup(&token);
    // A cron turn token resolves back to its job; the request runs inside that job's cron scope.
    // Everything else — internal token, hub token, API token — carries None, so the approval
    // gates read "interactive" no matter what the scheduler is doing right now.
    let cron_job = firebat_core::utils::cron_context::job_of_turn_token(&token);
    firebat_core::utils::pending_tools::BORN_OF_TURN
        .scope(is_turn, firebat_core::utils::hub_context::CURRENT_HUB
        .scope(hub_ctx, firebat_core::utils::cron_context::CRON_JOB
        .scope(cron_job, async move {
    match req.method.as_str() {
        "initialize" => {
            let id = req.id.unwrap_or(Value::Null);
            let body = serde_json::json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "firebat", "version": env!("CARGO_PKG_VERSION") },
            });
            rpc_success(id, body)
        }
        "tools/list" => {
            let id = req.id.unwrap_or(Value::Null);
            let tools = state.tools.read().await;
            let mut items: Vec<ToolListItem> = Vec::with_capacity(tools.len());
            for t in tools.values() {
                if !is_tool_visible(&state, &t.name) {
                    continue;
                }
                if key_modules.is_some() && !MODULE_KEY_TOOLS.contains(&t.name.as_str()) {
                    continue;
                }
                items.push(ToolListItem {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    input_schema: schema_for_scope(&state, t, &scope).await,
                });
            }
            drop(tools);
            // 스펙이 SHOULD 로 요구하는 결정적 순서(2026-07-28). 이유가 우리 것이다 —
            // 목록이 매번 같아야 클라이언트가 캐시하고 프롬프트 프리픽스 캐시가 산다.
            // HashMap 순회는 프로세스마다 시드가 달라 재시작하면 순서가 바뀐다.
            items.sort_by(|a, b| a.name.cmp(&b.name));
            rpc_success(id, serde_json::json!({ "tools": items }))
        }
        "tools/call" => {
            let id = req.id.unwrap_or(Value::Null);
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Object(Default::default()));
            inject_hub_owner(&mut args);
            if name.is_empty() {
                return rpc_error(id, -32602, "missing 'name' parameter");
            }
            let tool = {
                let tools = state.tools.read().await;
                tools.get(&name).map(|t| t.handler.clone())
            };
            let Some(handler) = tool else {
                // unknown tool — JSON-RPC error 대신 tool result (isError: true) 로 반환.
                // 옛 = -32601 rpc_error 를 쓰던 곳. 단 CLI 자체 MCP loop (Claude Code / Codex / Gemini CLI)
                // 안에서 JSON-RPC error 는 LLM 에 명확히 전달되지 못해 hallucinate 도구
                // (TaskCreate / TaskUpdate / task_create / add_task 등) 호출 retry 를 유발한다.
                // tool result 형태로 반환하면 LLM 이 "다음 turn 에서 정공 도구 선택" 으로 인식한다.
                let available_preview: Vec<String> = {
                    let tools = state.tools.read().await;
                    let mut keys: Vec<String> = tools.keys().cloned().collect();
                    keys.sort();
                    keys.into_iter().take(15).collect()
                };
                let msg = format!(
                    "'{}' 도구는 존재하지 않습니다. 작업 예약 = schedule_task / 즉시 실행 = run_task / plan 카드 = propose_plan. 'tools/list' 에 있는 도구만 사용하세요. 일부 사용 가능 도구: {}",
                    name,
                    available_preview.join(", ")
                );
                let content = vec![ContentBlock {
                    block_type: "text",
                    text: serde_json::json!({ "error": msg }).to_string(),
                }];
                return rpc_success(
                    id,
                    serde_json::json!({ "content": content, "isError": true }),
                );
            };
            if hub_blocks_tool(&name) {
                let content = vec![ContentBlock {
                    block_type: "text",
                    text: serde_json::json!({
                        "error": format!("이 hub 에서는 '{}' 도구 사용이 허용되지 않습니다.", name)
                    })
                    .to_string(),
                }];
                return rpc_success(id, serde_json::json!({ "content": content, "isError": true }));
            }
            if let Some(modules) = key_modules.as_deref() {
                if let Some(msg) = module_key_refusal(&name, &args, modules) {
                    let content = vec![ContentBlock {
                        block_type: "text",
                        text: serde_json::json!({ "error": msg }).to_string(),
                    }];
                    return rpc_success(id, serde_json::json!({ "content": content, "isError": true }));
                }
            }
            let call = gated_tool_call(&state, &name, args, &handler, &token, &scope);
            // A module key reaches two tools and `cache_read` is not one of them, so a response
            // cut to a preview would be cut for good — this caller gets its rows whole.
            let outcome = if key_modules.is_some() {
                firebat_core::utils::auto_cache::for_caller_without_cache(call).await
            } else {
                call.await
            };
            match outcome {
                Ok(mut result) => {
                    if let Some(o) = origin.as_deref() {
                        absolutize_upload_urls(&mut result, o);
                    }
                    let text = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
                    let content = vec![ContentBlock {
                        block_type: "text",
                        text,
                    }];
                    rpc_success(id, serde_json::json!({ "content": content, "isError": false }))
                }
                Err(err) => {
                    let content = vec![ContentBlock {
                        block_type: "text",
                        text: serde_json::json!({"error": err}).to_string(),
                    }];
                    rpc_success(id, serde_json::json!({ "content": content, "isError": true }))
                }
            }
        }
        m if m.starts_with("notifications/") => notification_accepted(),
        other => rpc_error(
            req.id.unwrap_or(Value::Null),
            -32601,
            &format!("method not found: {}", other),
        ),
    }
        })))
        .await
}

/// A JSON-RPC notification is accepted and never answered. Streamable HTTP: the server "MUST
/// return HTTP status code 202 Accepted with no body". This sent 204 for `initialized` (and
/// "method not found" for every other notification), and a client that takes only 202 stopped
/// right after `initialize` — Muse's template client, 2026-12-18.
fn notification_accepted() -> axum::response::Response {
    StatusCode::ACCEPTED.into_response()
}

fn rpc_success(id: Value, result: Value) -> axum::response::Response {
    Json(JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result,
    })
    .into_response()
}

fn rpc_error(id: Value, code: i32, message: &str) -> axum::response::Response {
    Json(JsonRpcError {
        jsonrpc: "2.0",
        id,
        error: JsonRpcErrorBody {
            code,
            message: message.to_string(),
            data: None,
        },
    })
    .into_response()
}

// ── tool-procedure state — L1 grounding corpus + discovery-first gate ─────────
//
// Both procedures need to know what already happened before this call: a declared opaque param
// (a stock code) must trace to something the model actually observed, and a multi-action sysmod
// call runs only after `get_action_schema(module, action)` was fetched for that exact pair.
//
// This file used to keep both itself — an `observed_store` and a `schema_seen_store`, each a
// per-session deque with a 30-minute window — while the FC path kept turn-local copies of the
// same two things. One conversation reached from both transports therefore had two answers to
// the same question, and every gate had to be planted twice. Both now live in
// `firebat_core::utils::conversation_scope`, keyed by conversation (falling back to the caller's
// token), so a CLI turn and the chat turn that spawned it share one state.

/// The published schema for one tool in one scope: the typed form once this conversation has
/// fetched an action's schema, the thin form until then.
///
/// The gate and the form read the SAME store, which is the point — the ladder's state decides both
/// "may you call this" and "here is the shape", so a client can never be gated on a step it was
/// shown no form for.
async fn schema_for_scope(state: &Arc<McpServerState>, tool: &McpTool, scope: &str) -> Value {
    let forms = state.forms.read().await;
    let Some((module, form)) = forms.get(&tool.name) else { return tool.input_schema.clone() };
    let discovered = conversation_scope::discovered_actions(scope, module);
    firebat_core::managers::ai::sysmod_surface::parameters_for(form, &discovered)
        .unwrap_or_else(|| tool.input_schema.clone())
}

/// The scope key for one MCP request.
///
/// A turn token registered with a conversation resolves to that conversation, so the CLI's own
/// tool loop lands on the state its chat turn is building. An unbound token — an external MCP
/// client (Claude Code, Cursor), the stdio pseudo-token — keys by the token exactly as the old
/// per-session stores did.
fn tool_scope_key(token: &str) -> String {
    conversation_scope::scope_key(
        firebat_core::utils::hub_context::conversation_id_of_token(token).as_deref(),
        token,
    )
}

/// The scope of one HTTP request: a module key keeps its own (a day, across connections), every
/// other caller is its conversation or its token.
fn call_scope(token: &str, on_module_key: bool) -> String {
    if on_module_key {
        conversation_scope::module_key_scope(token)
    } else {
        tool_scope_key(token)
    }
}

/// CLI 자기 홈(temp)에 떨어진 이미지 파일 경로를 갤러리 URL 로 치환한다.
///
/// 왜 게이트인가: CLI(codex)가 자기 내장 이미지 도구를 쓰면 **로컬 파일 경로**만 손에 쥐고, 그걸
/// 그대로 Firebat 도구 인자에 넣는다. 2026-07-28 실측 — 발행된 페이지 spec 에
/// `"src": "/tmp/firebat-codex-home/generated_images/…/call_….png"` 가 박혀 브라우저에서 이미지가
/// 안 떴다. 턴 종료 후 수확(AiManager)은 채팅엔 붙지만 **이미 실행된 save_page 는 못 고친다** —
/// 인자가 지나가는 이 지점이 유일하게 이른 choke point 이고, save_page·render·tts 어디로 가든 걸린다.
///
/// 범위 = **temp 디렉토리 아래 + 이미지 확장자 + 실재하는 파일**. CLI 홈이 temp 에 있다는 사실만
/// 쓰므로 codex 전용 로직이 아니고, 임의 호스트 경로 읽기로 번지지도 않는다
/// (`/user/media/x.png` 같은 URL 은 실재 파일이 아니라 자연히 제외).
async fn substitute_cli_local_images(state: &Arc<McpServerState>, args: Value) -> Value {
    let Some(importer) = state.image_import.as_ref() else {
        return args;
    };
    let mut paths: Vec<String> = Vec::new();
    collect_local_image_paths(&args, &mut paths);
    if paths.is_empty() {
        return args;
    }
    let mut out = args;
    for path in paths {
        let Ok(binary) = tokio::fs::read(&path).await else {
            continue;
        };
        let ext = std::path::Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let content_type = match ext.as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            _ => "image/png",
        };
        let input = firebat_core::managers::media::GenerateImageInput {
            // 그 파일을 만든 실제 프롬프트(rollout 의 call_id 조인). 못 찾으면 최소 표기.
            prompt: crate::llm::formats::cli_codex::extract_image_prompt(std::path::Path::new(&path))
                .unwrap_or_else(|| "CLI 내장 도구 생성 이미지".to_string()),
            model: Some("cli-codex-builtin".to_string()),
            scope: Some(firebat_core::ports::MediaScope::User),
            ..Default::default()
        };
        match importer.import_image(binary, content_type, input).await {
            Ok(saved) => {
                tracing::info!(
                    target: "media",
                    "CLI local image in tool args → media: {} → {}", path, saved.url
                );
                replace_string_value(&mut out, &path, &saved.url);
            }
            Err(e) => tracing::warn!(target: "media", "CLI local image import failed ({path}): {e}"),
        }
    }
    out
}

fn is_cli_local_image(s: &str) -> bool {
    const EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp"];
    let lower = s.to_ascii_lowercase();
    if !EXTS.iter().any(|e| lower.ends_with(e)) {
        return false;
    }
    let tmp = std::env::temp_dir();
    let p = std::path::Path::new(s);
    p.is_absolute() && p.starts_with(&tmp) && p.is_file()
}

fn collect_local_image_paths(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            if is_cli_local_image(s) && !out.contains(s) {
                out.push(s.clone());
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_local_image_paths(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_local_image_paths(x, out)),
        _ => {}
    }
}

/// 문자열 값 전체 치환 — 부분 일치(경로가 더 긴 문자열 안에 박힌 경우)도 함께.
fn replace_string_value(v: &mut Value, from: &str, to: &str) {
    match v {
        Value::String(s) => {
            if s.contains(from) {
                *s = s.replace(from, to);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| replace_string_value(x, from, to)),
        Value::Object(o) => o.values_mut().for_each(|x| replace_string_value(x, from, to)),
        _ => {}
    }
}

/// tools/call wrapper — discovery-first gate + L1 grounding check (before) + provenance record
/// (after). Both MCP transports (HTTP `handle_rpc` / stdio `dispatch_method`) route through here
/// so the gates cover both. Returns the handler's result; a rejection surfaces as `Err(hint)` →
/// the existing isError tool-result path delivers the hint to the model, which retries.
async fn gated_tool_call(
    state: &Arc<McpServerState>,
    name: &str,
    args: Value,
    handler: &Arc<dyn McpToolHandler>,
    token: &str,
    // Conversation when the token is bound to one, the token itself otherwise — the FC path of
    // the same conversation writes and reads this same scope. A module key has its own.
    scope: &str,
) -> Result<Value, String> {
    // CLI 로컬 이미지 경로 → 갤러리 URL (grounding 검사보다 먼저 — 치환된 값이 게이트를 통과해야).
    let args = substitute_cli_local_images(state, args).await;
    // Which module this call targets — from the handler, which knows, rather than from the tool
    // name, which only encodes it by convention. Both module gates below read this.
    let target_module = handler
        .target_module(&args)
        .filter(|m| !m.trim().is_empty());

    // Both module gates below read maps that the boot scan fills. Make sure this module is in
    // them before either one concludes it declared nothing.
    if let Some(module) = target_module.as_deref() {
        state.ensure_module_declarations(module).await;
    }

    // Discovery-first gate — before grounding on purpose: you discover the parameters before
    // you ground their values. Pipelines never pass here (internal dispatch), so unattended
    // flows stay untouched.
    if let Some(module) = target_module.as_deref() {
        let multi_action = state.action_selectors.read().await.contains(module);
        let action = args.get("action").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        if let (true, Some(act)) = (multi_action, action) {
            if !conversation_scope::schema_ok(scope, module, act) {
                tracing::info!(target: "discovery", tool = name, module = module, action = act,
                    "discovery-first reject — schema not fetched in this conversation window");
                return Err(conversation_scope::discovery_reject(scope, module, act));
            }
        }
    }
    if name == "get_action_schema" {
        if let (Some(m), Some(a)) = (
            args.get("module").and_then(|v| v.as_str()),
            args.get("action").and_then(|v| v.as_str()),
        ) {
            // Recorded on the attempt — a wrong id unlocks nothing the model can call.
            conversation_scope::record_schema(scope, m, a);
        }
    }
    // needs gate (v3) — a row-declared prerequisite module must have RUN in this conversation.
    // Cron CLI turns are exempt like the approval gate (operator-authored arguments).
    if let Some(module) = target_module.as_deref() {
        if !firebat_core::utils::cron_context::is_cron_context_active() {
            if let Some(mm) = state.module_manager.as_ref() {
                let gates = mm.action_gates(module).await;
                let act = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
                // Single-action modules key their one derived row by the module name.
                let declared = gates.needs.get(act).or_else(|| gates.needs.get(module));
                if let Some(list) = declared {
                    let unmet = conversation_scope::unmet_needs(scope, list);
                    if !unmet.is_empty() {
                        tracing::info!(target: "needs", tool = name, module = module, action = act,
                            unmet = ?unmet, "needs reject — declared prerequisite not run");
                        return Err(conversation_scope::needs_reject(module, act, &unmet));
                    }
                }
            }
        }
    }
    // Anything this call caches belongs to the conversation, not to a clock — it stays reachable
    // for exactly as long as the conversation does. A cron turn is already inside its own run's
    // scope (`in_cron_scope`), and re-entering here would hand its entries to whatever
    // conversation the job's CLI loop happens to be bound to.
    // Same helper the FC loop uses — the conversation is resolved from the turn token here and
    // read off `ai_opts` there, and after that the rule is one function for both.
    let conv = firebat_core::utils::hub_context::conversation_id_of_token(token);
    // Captured before `args` moves into the call — the action-scoped run ledger needs it after.
    let called_action: Option<String> = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let result =
        firebat_core::utils::cache_owner::in_conversation(conv.as_deref(), handler.call(args))
            .await;
    if let Ok(ref v) = result {
        // needs ledger — a successful module run satisfies `needs` declarations for the rest of
        // the window (mirror of the FC path; success only).
        if let Some(m) = target_module.as_deref() {
            if !matches!(v.get("success").and_then(Value::as_bool), Some(false)) {
                conversation_scope::record_run(scope, m);
                if let Some(a) = called_action.as_deref() {
                    // Mirror of the FC path — `needs: ["module:action"]` gates read this line.
                    conversation_scope::record_run(scope, &format!("{m}:{a}"));
                }
            }
        }
        // Produced-file receipt — the file card's evidence. A CLI model calls its tools inside its
        // OWN loop, so the FC harvester in `managers::ai` never sees these results and a CLI turn
        // that wrote a .docx showed no card at all. Recorded here as the result passes; the turn's
        // final assembly drains this same scope and merges.
        //
        // Only a SUCCESS counts, as on the FC path: a failed run can still carry a stale
        // `data.media` from a partial result, and a card is a claim that the file is there. A
        // result with no `success` field is a builtin that does not report one — not a failure.
        let failed = matches!(v.get("success").and_then(Value::as_bool), Some(false));
        if !failed {
            if let Some(f) = conversation_scope::produced_file_of_result(v) {
                tracing::info!(
                    target: "media", tool = name, url = %f.url,
                    "produced file recorded for this conversation's turn"
                );
                conversation_scope::record_produced_file(
                    scope,
                    &f.url,
                    &f.name,
                    f.content_type.as_deref(),
                );
            }
        }
    }
    result
}

async fn handle_sse(
    State(state): State<Arc<McpServerState>>,
    axum::extract::Query(q): axum::extract::Query<TokenQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(status) = verify_token(&state, &headers, q.token.as_deref()) {
        if module_key(&state, &headers, q.token.as_deref()).await.is_none() {
            return (status, "unauthorized").into_response();
        }
    }
    // SSE streaming — 추후 도입 (listChanged 알림 등).
    // 현재는 빈 응답 (Claude CLI 의 long-polling 형 streamable HTTP 호환 위해 200 응답만).
    (StatusCode::OK, "").into_response()
}

/// Module asset static serving — `GET /module-assets/:module/:file` (public, no token).
///
/// Serves images bundled inside a module directory (`system|user/modules/<m>/assets/<file>`)
/// so pages/templates can reference stable URLs (page↔module binding, plan S5).
/// Security: strict segment charset + `..` rejection + extension allowlist + assets/ only
/// (no traversal into module source), CSP `default-src 'none'` + nosniff (svg XSS mitigation).
const MODULE_ASSET_EXTS: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
    ("svg", "image/svg+xml"),
    ("ico", "image/x-icon"),
];

fn safe_asset_segment(s: &str) -> bool {
    // 한글 등 유니코드 파일명 허용 (2026-07-18 사용자 정정 — ASCII 전용 아님).
    // 진짜 가드는 구조적인 것: 경로 구분자·`..`·제어문자·Windows 예약 문자 차단 + 길이 캡.
    // 단일 세그먼트 보장(구분자 불가) → join 이 assets/ 직속을 벗어날 수 없다.
    !s.is_empty()
        && s.len() <= 255
        && !s.contains("..")
        && s.chars().all(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
}

/// asset 404 — 브라우저 직접 방문(Accept: text/html)은 사이트 404 페이지와 같은 톤의
/// 스타일된 안내(맨몸 "not found" 텍스트 = 만들다 만 느낌, 2026-07-18 사용자 피드백),
/// `<img>`·프로그램 요청은 가벼운 텍스트 유지.
fn module_asset_not_found(headers: &HeaderMap) -> axum::response::Response {
    let wants_html = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("text/html"));
    if wants_html {
        let html = "<!DOCTYPE html><html lang=\"ko\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>404 — 파일을 찾을 수 없습니다</title>\
<style>body{margin:0;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI','Malgun Gothic',sans-serif;\
background:#fff;color:#0f172a;display:flex;align-items:center;justify-content:center;min-height:100vh}\
main{text-align:center;padding:24px}h1{font-size:72px;font-weight:800;margin:0 0 8px}\
p.t{font-size:20px;font-weight:600;margin:0 0 6px}p.s{font-size:14px;color:#64748b;margin:0 0 20px}\
a{display:inline-block;background:#2563eb;color:#fff;text-decoration:none;font-size:14px;font-weight:600;\
border-radius:8px;padding:10px 18px}</style></head><body><main><h1>404</h1>\
<p class=\"t\">파일을 찾을 수 없습니다</p><p class=\"s\">요청하신 모듈 이미지가 존재하지 않습니다.</p>\
<a href=\"/\">홈으로</a></main></body></html>";
        (
            StatusCode::NOT_FOUND,
            [("content-type", "text/html; charset=utf-8")],
            html,
        )
            .into_response()
    } else {
        (StatusCode::NOT_FOUND, "not found").into_response()
    }
}

async fn handle_module_asset(
    axum::extract::Path((module, file)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !safe_asset_segment(&module) || !safe_asset_segment(&file) {
        return module_asset_not_found(&headers);
    }
    let ext = file.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let Some((_, mime)) = MODULE_ASSET_EXTS.iter().find(|(e, _)| *e == ext) else {
        return module_asset_not_found(&headers);
    };
    let root = std::env::var("FIREBAT_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
    for base in ["system", "user"] {
        let path = root.join(base).join("modules").join(&module).join("assets").join(&file);
        if let Ok(bytes) = tokio::fs::read(&path).await {
            return (
                StatusCode::OK,
                [
                    ("content-type", (*mime).to_string()),
                    ("cache-control", "public, max-age=3600".to_string()),
                    ("content-security-policy", "default-src 'none'".to_string()),
                    ("x-content-type-options", "nosniff".to_string()),
                ],
                bytes,
            )
                .into_response();
        }
    }
    module_asset_not_found(&headers)
}

/// Body cap on the upload route — above every module's own limit, so an oversize file is answered
/// by the module's declaration (413 with its number) rather than cut off here.
const UPLOAD_ROUTE_BODY_LIMIT: usize = 64 * 1024 * 1024;

#[derive(serde::Deserialize)]
pub struct UploadQuery {
    pub exp: Option<i64>,
    pub sig: Option<String>,
}

fn json_status(status: u16, body: Value) -> axum::response::Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        [("cache-control", "no-store")],
        Json(body),
    )
        .into_response()
}

/// `POST /upload/:module/:slot?exp=&sig=` — a file posted to an address a module handed out
/// (`_uploadSlots`). No token: the signature in the address is the permission.
async fn handle_upload(
    State(state): State<Arc<McpServerState>>,
    axum::extract::Path((module, slot)): axum::extract::Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<UploadQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let Some(mm) = state.module_manager.as_ref() else {
        return json_status(503, serde_json::json!({"success": false, "error": "modules are not wired on this server"}));
    };
    let (Some(exp), Some(sig)) = (q.exp, q.sig.as_deref()) else {
        return json_status(
            403,
            serde_json::json!({"success": false, "error": "exp and sig are required — post to the address exactly as the module handed it out"}),
        );
    };
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let sha = headers
        .get("x-content-sha256")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match mm
        .accept_upload(&module, &slot, exp, sig, &content_type, sha.as_deref(), body.to_vec())
        .await
    {
        Ok(v) => {
            tracing::info!(target: "upload", "upload accepted {module}/{slot}");
            json_status(200, v)
        }
        Err(r) => {
            tracing::info!(target: "upload", "upload refused {module}/{slot} {}: {}", r.status, r.error);
            json_status(r.status, serde_json::json!({"success": false, "error": r.error}))
        }
    }
}

/// `GET /module-status/:module` — the output of a module's declared `publicStatus` action. No
/// token; a module without the declaration answers 404.
async fn handle_module_status(
    State(state): State<Arc<McpServerState>>,
    axum::extract::Path(module): axum::extract::Path<String>,
) -> axum::response::Response {
    let Some(mm) = state.module_manager.as_ref() else {
        return json_status(503, serde_json::json!({"error": "status unavailable"}));
    };
    match mm.public_status(&module).await {
        Ok(v) => json_status(200, v),
        Err(404) => json_status(404, serde_json::json!({"error": "no public status here"})),
        Err(code) => json_status(code, serde_json::json!({"error": "status unavailable"})),
    }
}

/// MCP HTTP server router.
pub fn build_router(state: Arc<McpServerState>) -> Router {
    Router::new()
        .route("/mcp", post(handle_rpc).get(handle_sse))
        .route("/module-assets/:module/:file", get(handle_module_asset))
        .route(
            "/upload/:module/:slot",
            post(handle_upload).layer(axum::extract::DefaultBodyLimit::max(UPLOAD_ROUTE_BODY_LIMIT)),
        )
        .route("/module-status/:module", get(handle_module_status))
        .with_state(state)
}

/// SysmodToolHandler — system/modules 의 sysmod 자동 등록. 옛 mcp/internal-server.ts:589-668 1:1.
/// ModuleManager.run(name, data) 위임 — Rust ModuleService.Run 의 단순 분기 활용 (path 형태는 sandboxExecute).
pub struct SysmodToolHandler {
    /// The module this handler was registered for, or `None` on the shared executor rung
    /// (`run_module_action`), where each call names its own module.
    pub module_name: Option<String>,
    pub module_manager: Arc<ModuleManager>,
}

impl SysmodToolHandler {
    /// The module a call runs: this handler's own, else the one the call names.
    fn module_of(&self, args: &Value) -> Option<String> {
        if let Some(m) = &self.module_name {
            return Some(m.clone());
        }
        args.get("module")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

#[async_trait::async_trait]
impl McpToolHandler for SysmodToolHandler {
    /// The gates ask here rather than parsing the published name. One handler per module answers
    /// with its own; the executor answers with the call's.
    fn target_module(&self, args: &Value) -> Option<String> {
        self.module_of(args)
    }

    async fn call(&self, args: Value) -> Result<Value, String> {
        let Some(module_name) = self.module_of(&args) else {
            return Ok(serde_json::json!({
                "success": false,
                "error": "`module` is required. search_module_actions(query) returns it on every row.",
            }));
        };
        // `module` addressed the rung, not the module — the sandbox would reject it as an
        // unexpected property. Removed only when the call supplied it.
        let mut args: Value = args;
        if self.module_name.is_none() {
            if let Some(o) = args.as_object_mut() {
                o.remove("module");
            }
        }
        // Hub visitor 가드 — hub_context 활성 상태에서 allowed_sysmods 에 없는 sysmod 호출 차단.
        // ai.rs:669-694 의 hub filter 는 tools.is_empty() 분기 (API 모델) 만 처리해 CLI 모델
        // (supports_mcp=true) 의 자체 MCP loop 에서는 우회된다. 본 가드 = MCP path 보안용.
        if firebat_core::utils::hub_context::is_sysmod_blocked_for_hub(&module_name) {
            return Ok(serde_json::json!({
                "success": false,
                "error": format!(
                    "이 hub 에서는 sysmod '{}' 사용이 허용되지 않습니다.",
                    module_name
                ),
            }));
        }
        // 활성화 토글 가드 — 사용자가 시스템 설정에서 OFF 한 sysmod 는 호출 시점 차단.
        // tools/list 는 시작 시점 1회 등록이라 캐시된 도구 list 가 enabled 토글 변경 반영 0
        // (CLI 모드 / hosted MCP 가 list 캐시 보유). 호출 시점 가드가 single source of truth.
        if !self.module_manager.is_enabled(&module_name) {
            return Ok(serde_json::json!({
                "success": false,
                "error": format!(
                    "모듈 '{}' 가 비활성화되어 있습니다. 시스템 설정에서 활성화 후 다시 시도하세요.",
                    module_name
                ),
            }));
        }
        let data = if args.is_null() {
            Value::Object(Default::default())
        } else {
            args
        };
        // requiresApproval gate (#1-9b slice 1, FC 게이트 미러) — 실주문 등 config 선언 액션.
        // interactive = 승인 카드(pending) / cron = ALLOWED (스케줄 등록 승인 카드 통과 = 잡에
        // 담긴 액션(실주문 포함) 승인으로 간주 — 사용자 확정 2026-07-07, destructive 빌트인
        // passthrough 와 동일 철학) / hub = 차단(root 계좌).
        let action_name = data.get("action").and_then(|v| v.as_str()).unwrap_or("");
        // uiOnly — refused on every surface including cron, because a schedule calling it is the
        // machine deciding after all (the module already refuses unattended; this stops the call
        // one layer earlier and says where the action lives).
        if !action_name.is_empty() {
            let cfg = match self
                .module_manager
                .get_module_config("user", &module_name)
                .await
            {
                Some(c) => Some(c),
                None => {
                    self.module_manager
                        .get_module_config("system", &module_name)
                        .await
                }
            };
            // Dual-home, like the FC and pipeline gates: the action's own catalog row
            // (`"uiOnly": true`) ∨ the legacy top-level list. Reading only the list let every
            // row-declared screen action through on this transport once the rows became the home.
            let gates = self.module_manager.action_gates(&module_name).await;
            let cfg_val = cfg.unwrap_or(Value::Null);
            if firebat_core::utils::pending_tools::ui_only_gated(&cfg_val, &gates, action_name) {
                return Ok(serde_json::json!({
                    "success": false,
                    "error": firebat_core::utils::pending_tools::ui_only_refusal(
                        &module_name, action_name),
                    "uiOnly": true,
                }));
            }
        }
        if !action_name.is_empty()
            && !firebat_core::utils::cron_context::is_cron_context_active()
        {
            let cfg = match self
                .module_manager
                .get_module_config("user", &module_name)
                .await
            {
                Some(c) => Some(c),
                None => {
                    self.module_manager
                        .get_module_config("system", &module_name)
                        .await
                }
            };
            // Dual-home (v2): the action's own catalog row ∨ the legacy top-level list.
            let gates = self.module_manager.action_gates(&module_name).await;
            let cfg_val = cfg.clone().unwrap_or(Value::Null);
            if firebat_core::utils::pending_tools::approval_gated(&cfg_val, &gates, action_name) {
                if firebat_core::utils::hub_context::is_hub_context_active() {
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": "실주문 등 승인 필요 액션은 hub 에서 사용할 수 없습니다.",
                        "approvalBlocked": "hub",
                    }));
                }
                let pargs = firebat_core::utils::pending_tools::PendingActionArgs::RunModule(
                    firebat_core::utils::pending_tools::RunModuleArgs {
                        module: module_name.clone(),
                        input: data.clone(),
                    },
                );
                let summary = format!("실행 승인: {} · {}", module_name, action_name);
                let plan_id = firebat_core::utils::pending_tools::create_pending_scoped(
                    pargs, &summary, None,
                );
                return Ok(serde_json::json!({
                    "success": true,
                    "pending": true,
                    "planId": plan_id,
                    "summary": summary,
                    "note": "사용자 승인 카드가 표시됩니다 — 승인 전 실행되지 않으며, 같은 호출을 재시도하지 마세요.",
                }));
            }
        }
        match self.module_manager.run(&module_name, &data).await {
            Ok(output) => {
                if output.success {
                    Ok(firebat_core::utils::module_envelope::success_envelope(output.data))
                } else {
                    // i18n lookup — sysmod 의 응답 `{success: false, errorKey: "X.Y", errorParams: {...}}`
                    // → `module.{module_name}.X.Y` 의 i18n 변환. fallback: 옛 raw error string.
                    let error_msg = resolve_sysmod_error(&module_name, &output);
                    Ok(serde_json::json!({
                        "success": false,
                        "error": error_msg,
                    }))
                }
            }
            Err(e) => Err(e),
        }
    }
}

/// sysmod 의 응답 `{errorKey, errorParams}` → i18n lookup. fallback: raw error.
fn resolve_sysmod_error(module_name: &str, output: &firebat_core::ports::ModuleOutput) -> String {
    // 새 패턴 — sysmod 의 envelope `{success: false, errorKey: "X.Y", errorParams: {...}}`.
    // sandbox 의 ModuleOutput.error_key / error_params 가 채워진 경로.
    if let Some(key) = &output.error_key {
        let params_obj = output.error_params.as_ref().and_then(|v| v.as_object());
        let owned: Vec<(String, String)> = params_obj
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| {
                        let s = match v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        (k.clone(), s)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let refs: Vec<(&str, &str)> =
            owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let full_key = format!("module.{}.{}", module_name, key);
        return firebat_core::i18n::t(&full_key, None, &refs);
    }
    // 옛 raw error fallback (legacy 호환)
    output
        .error
        .clone()
        .unwrap_or_else(|| "module failed".to_string())
}

/// The MCP transport's own decoration of the shared surface description.
///
/// Everything about *the module* — its text, its declared tags — comes from
/// `sysmod_surface::build_surface`. What this adds is addressed to the hosted-MCP client, not to
/// the module: the `[시스템 모듈] ` badge that separates modules from builtin tools in a CLI's flat
/// tool list, and the required-secrets hint that tells a CLI model to call `request_secret`
/// instead of failing on a missing key. Keeping them here is deliberate — they are transport
/// decoration, so planting them in the shared builder would push MCP wording onto the FC surface.
///
/// `capability` used to be appended here, which made it a line one transport had and the other
/// did not — the drift this shared builder exists to prevent. It says which modules substitute
/// for each other, and that decides something only when two of them are side by side being
/// compared, so it now rides the `search_module_actions` rows, where both transports read it.
fn decorate_for_mcp(surface_description: &str, config: &Value) -> String {
    let names = firebat_core::utils::secret_schema::secret_names(config);
    let secrets = if names.is_empty() {
        String::new()
    } else {
        format!("\n필요 시크릿: {} (미설정 시 request_secret 호출)", names.join(", "))
    };
    format!("[시스템 모듈] {surface_description}{secrets}")
}

/// Scan system/modules config.json → register ONE thin `sysmod_<name>` tool per module.
/// Params are hidden (Part 1-B) — the model discovers them via search_module_actions →
/// get_action_schema, then calls with flat args (module.rs validates). No domain-split tools:
/// action-level scoping is done by search, so both FC and MCP expose one tool per module.
pub async fn register_sysmod_tools(
    state: &Arc<McpServerState>,
    module_manager: Arc<ModuleManager>,
) {
    let entries = module_manager.list_system().await;
    for entry in entries {
        let config = match module_manager
            .get_module_config("system", &entry.name)
            .await
        {
            Some(c) => c,
            None => continue,
        };
        // Under the uniform 4-step procedure (Part 1-B) every module is ONE thin tool —
        // action-level scoping is done by search_module_actions (which returns {module, action}),
        // not by domain-split tools. The old `domains` split (option C) only existed to narrow the
        // action enum inside the now-thin schema, so it is dropped: this also aligns MCP with the
        // FC path (dynamic_tools.rs = one sysmod_<name> per module) so `search_module_actions` →
        // call resolves to a single, predictable tool name on both paths.
        // ONE derivation, shared with the FC registry: description base + tags, the thin parameter
        // schema (discovery-gate notice included), the selector judgment, the L1 grounding
        // declaration. Everything below is transport decoration layered on top of it.
        let surface = sysmod_surface::build_surface(&entry.name, &config);

        // MCP-only decoration ①: the published tool NAME. The surface names the tool
        // `sysmod_<module>` verbatim (`sysmod_kakao-map`); MCP has always published the underscore
        // form (`sysmod_kakao_map`), which is what every connected client's cached tool list and
        // every skill doc already says, so the substitution stays and `SysmodToolHandler` keeps the
        // dispatch-side undo ('_'→'-'). Derived from the surface's module name, never re-read from
        // the config, so the two names cannot drift apart.
        let tool_name = format!("sysmod_{}", surface.module.replace('-', "_"));

        // MCP-only decoration ②: the hosted-client badge + required-secrets hint, appended after
        // the shared description. CLI clients read the secrets line to reach for request_secret
        // rather than failing on a missing key.
        let description = decorate_for_mcp(&surface.description, &config);

        let tool = McpTool {
            name: tool_name.clone(),
            description,
            input_schema: surface.thin_parameters,
            handler: Arc::new(SysmodToolHandler {
                module_name: Some(surface.module.clone()),
                module_manager: module_manager.clone(),
            }),
        };
        state.register(tool).await;
        // Step-three material, kept for the list handler to fill in per conversation (the FC
        // registry's `forms` map, mirrored).
        state
            .forms
            .write()
            .await
            .insert(tool_name.clone(), (surface.module.clone(), surface.form.clone()));
        // Both keyed by MODULE — see the field docs. The tool name that happens to carry a
        // module today is a publishing decision, and the gates must not depend on it.
        if surface.has_action_selector {
            state
                .action_selectors
                .write()
                .await
                .insert(surface.module.clone());
        }
        // Scanned — so a later miss genuinely means "not seen at boot", not "declares nothing".
        state
            .known_modules
            .write()
            .await
            .insert(surface.module.clone());
    }

    // The rung itself — the same handler, with no module of its own, so every gate it carries
    // (hub allowlist, enabled toggle, uiOnly, requiresApproval) runs for an executor call exactly
    // as it does for a per-module one. Registering the core definition through the auto-sync
    // proxy instead would have routed around all four, and one of them is what stands between a
    // model and a live order.
    let exec = sysmod_surface::MODULE_EXEC_TOOL;
    state
        .register(McpTool {
            name: exec.to_string(),
            description: sysmod_surface::exec_description(),
            input_schema: sysmod_surface::exec_parameters(),
            handler: Arc::new(SysmodToolHandler {
                module_name: None,
                module_manager: module_manager.clone(),
            }),
        })
        .await;
}

/// RenderUnifiedHandler — 단일 `render` 도구 (옵션 E hybrid, 2026-05-14).
///
/// 옛 26개 render_* 도구 폐기 → 단일 `render({ blocks: [{type, props}] })` 로 통합.
/// type 별 propsSchema 검증 (components.json) — 실패 시 LLM 에게 에러 회신 + retry 유도.
/// 결과는 `{ success: true, blocks: [{type:"component", name, props}] }` — Frontend ChatBubble 가
/// 그대로 렌더.
///
/// 장점: LLM tool list 토큰 ~70% 절감 + 새 컴포넌트 추가 시 components.json 만 수정.
pub struct RenderUnifiedHandler;

#[async_trait::async_trait]
impl McpToolHandler for RenderUnifiedHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // 실행 본체는 core 의 단일 소스에 있음 (ToolManager FC 경로와 공유 → drift 차단).
        // tool_mode=true: reject components other than code/math/diagram (force fence, block Korean corruption).
        firebat_core::managers::ai::render_exec::render_blocks(&args, true, None)
    }
}

/// 단일 `render` MCP 도구 등록. schema enum = 런타임 tool_mode 허용 타입(code/math/diagram)과 **동일 소스**.
/// 그 외 모든 컴포넌트는 reply 텍스트 `firebat-render` fence 로 — 도구 인자에 한국어를 넣으면 철자가 깨진다.
/// (옛 버그: enum 이 component_names()(전체)라 스키마↔런타임 드리프트 → 모델이 table 을 도구로 보내 거부·왕복.)
pub async fn register_render_tools(state: &Arc<McpServerState>) {
    let names: Vec<Value> = firebat_core::managers::ai::render_exec::TOOL_ALLOWED_TYPES
        .iter()
        .map(|n| Value::String((*n).to_string()))
        .collect();
    let description = "코드/마크업 계열 컴포넌트(code / math / diagram) 전용 렌더링 도구. blocks 배열, \
        각 block = `type` + `props`. **그 외 모든 컴포넌트(table / callout / text / chart / quiz / …)는 \
        이 도구로 만들지 말고 reply 텍스트에 ```firebat-render``` fence 로 직접 쓰세요** — 도구 인자에 넣으면 \
        한국어 철자가 깨집니다. 도구가 code/math/diagram 외 type 을 받으면 거부합니다."
        .to_string();
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "blocks": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        "type": { "type": "string", "enum": names },
                        // Same three schemas the FC path publishes — the form exists, so hand it
                        // over rather than making the model recall it.
                        "props": firebat_core::managers::ai::component_registry::merged_props_schema(
                            firebat_core::managers::ai::render_exec::TOOL_ALLOWED_TYPES,
                        )
                    },
                    "required": ["type", "props"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["blocks"],
        "additionalProperties": false
    });
    let tool = McpTool {
        name: "render".to_string(),
        description,
        input_schema: schema,
        handler: Arc::new(RenderUnifiedHandler),
    };
    state.register(tool).await;
}

// ════════════════════════════════════════════════════════════════════════════
// Builtin tool handlers — 옛 mcp/internal-server.ts 의 30+ 도구 1:1 port.
// 각 handler 가 매니저 위임. 모든 매니저는 register_builtin_tools 가 한 번에 주입.
// ════════════════════════════════════════════════════════════════════════════

fn schema_object(props: serde_json::Value) -> Value {
    serde_json::json!({"type": "object", "properties": props, "additionalProperties": false})
}

fn obj_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str().map(String::from))
}
fn obj_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| v.as_i64())
}
fn obj_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

// ── PageService 도구 ──────────────────────────────────────────────────────

pub struct ListPagesHandler {
    pub page: Arc<PageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ListPagesHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // project (hub: injected) → hub visitor sees only their own pages. admin (None) = full list.
        let items = self.page.list_scoped(obj_str(&args, "project").as_deref());
        Ok(serde_json::json!({"success": true, "data": items}))
    }
}

pub struct GetPageHandler {
    pub page: Arc<PageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for GetPageHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let slug = obj_str(&args, "slug").ok_or_else(|| "slug 필수".to_string())?;
        // project (hub: injected) → return None for pages outside the visitor's scope. admin = no check.
        match self.page.get_scoped(&slug, obj_str(&args, "project").as_deref()) {
            Some(rec) => Ok(serde_json::json!({"success": true, "data": rec})),
            None => Ok(serde_json::json!({"success": false, "error": "page not found"})),
        }
    }
}

/// admin context 면 pending 결과 반환 (Some). cron context 면 None — caller 가 기존 동작 진행.
///
/// 옛 TS commit 262bc78 의 `globalThis.__firebatCronAgentJobId` 분기 Rust port. CLI 모델의 자체
/// MCP loop 가 destructive 도구 (save_page / delete_* / schedule_task / cancel_cron_job) 호출 시
/// 본 helper 통과 — admin chat 호출이면 pending action 생성 → 사용자 ✓ 승인해야 실행. cron 자동
/// 실행 (요청이 그 잡의 cron scope 안 — 턴 토큰이 증명) 이면 우회 후 직접 실행.
fn pending_or_passthrough(
    args: &Value,
    tool_name: &str,
    summary_fn: impl FnOnce(&Value) -> String,
) -> Option<Value> {
    // cron auto-run = passthrough (no human to approve in a cron context).
    // hub visitors NOW get the same approval card as admin (#10): the destructive tool is staged as a
    // pending(hub_scope) instead of executing immediately, and the visitor approves via
    // /api/hub/<slug>/plan which executes in their own owner scope. (old: hub also passthrough — the
    // tools are owner-scoped so it was safe, but hub=admin principle → give the approval card.)
    if firebat_core::utils::cron_context::is_cron_context_active() {
        return None;
    }
    let pending_args = match firebat_core::utils::pending_tools::PendingActionArgs::from_call(
        tool_name, args,
    ) {
        Ok(t) => t,
        Err(e) => return Some(serde_json::json!({"success": false, "error": e})),
    };
    let summary = summary_fn(args);
    // hub scope (inst:sid) if in a hub context — recorded on the pending so /api/hub/<slug>/plan can
    // cross-tenant-guard + re-apply the owner scope at commit. None = admin.
    let hub_scope = firebat_core::utils::hub_context::active_hub_owner().map(|(inst, sid)| {
        if sid.is_empty() { inst } else { format!("{}:{}", inst, sid) }
    });
    let plan_id =
        firebat_core::utils::pending_tools::create_pending_scoped(pending_args, &summary, hub_scope);
    let mut payload = serde_json::json!({
        "success": true,
        "pending": true,
        "planId": plan_id,
        "name": tool_name,
        "summary": summary,
        "args": args,
        "message": format!(
            "'{}' — 사용자 승인 대기 중입니다. 자동으로 실행되지 않았습니다.",
            summary
        ),
    });
    // schedule_task: runAt 이 이미 과거면 past-runat 상태로 — 프론트가 승인 대신 즉시보내기/시간변경
    // 버튼을 띄운다. FC(ai.rs) 게이트와 동일 동작 — 옛엔 MCP 만 빠져 CLI 경로 카드가 일반 승인으로
    // 뜨던 drift (어댑터는 status/originalRunAt 을 읽을 준비가 돼 있었음).
    if tool_name == "schedule_task" {
        if let Some(run_at) = args.get("runAt").and_then(|v| v.as_str()) {
            if firebat_core::utils::pending_tools::is_past_iso(run_at) {
                payload["status"] = serde_json::Value::String("past-runat".to_string());
                payload["originalRunAt"] = serde_json::Value::String(run_at.to_string());
            }
        }
    }
    Some(payload)
}

pub struct SavePageHandler {
    pub page: Arc<PageManager>,
    /// module 블록 publish-bake — cron 직접 저장 분기용 (admin/hub 는 pending → commit → gRPC Save 가 bake).
    pub module_manager: Arc<ModuleManager>,
    /// dataCacheKey 페이지 bake — 저장 시 sysmod 캐시 records 를 baked data 로 굳힘.
    pub sysmod_cache: Arc<SysmodCacheAdapter>,
}
#[async_trait::async_trait]
impl McpToolHandler for SavePageHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // admin context → pending 생성 (사용자 승인 카드). cron context → 직접 실행.
        // 옛 TS commit 262bc78 의 globalThis.__firebatCronAgentJobId 분기 Rust port.
        if let Some(r) = pending_or_passthrough(&args, "save_page", |s| {
            let slug = obj_str(s, "slug").unwrap_or_default();
            let overwrite = s.get("allowOverwrite").and_then(|v| v.as_bool()).unwrap_or(false);
            format!("페이지 저장: /{}{}", slug, if overwrite { " (덮어쓰기)" } else { "" })
        }) {
            return Ok(r);
        }
        let slug = obj_str(&args, "slug").ok_or_else(|| "slug 필수".to_string())?;
        let project = obj_str(&args, "project");
        let spec = match args.get("spec") {
            Some(v) => {
                // module 블록 publish-bake — 게이트는 page_binding 헬퍼 단일 소스.
                let mut spec = v.clone();
                firebat_core::utils::page_binding::bake_spec(
                    &mut spec,
                    &self.module_manager,
                    project.as_deref(),
                    Some(&self.sysmod_cache),
                )
                .await;
                serde_json::to_string(&spec).unwrap_or_default()
            }
            None => return Err("spec 필수".to_string()),
        };
        let status = obj_str(&args, "status").unwrap_or_else(|| "published".to_string());
        let visibility = obj_str(&args, "visibility");
        let password = obj_str(&args, "password");
        match self.page.save(
            &slug,
            &spec,
            &status,
            project.as_deref(),
            visibility.as_deref(),
            password.as_deref(),
        ) {
            // `project` echoes where the page actually landed — it may have been read out of the
            // spec, and a silent drop is what this used to be.
            Ok(landed) => Ok(serde_json::json!({
                "success": true,
                "slug": slug,
                "project": landed,
            })),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct DeletePageHandler {
    pub page: Arc<PageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for DeletePageHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        if let Some(r) = pending_or_passthrough(&args, "delete_page", |s| {
            format!("페이지 삭제: /{}", obj_str(s, "slug").unwrap_or_default())
        }) {
            return Ok(r);
        }
        let slug = obj_str(&args, "slug").ok_or_else(|| "slug 필수".to_string())?;
        // project (hub: injected by inject_hub_owner) scopes the delete — hub visitor can only delete
        // their own page. admin (no project) = unscoped. Closes the cross-tenant delete gap.
        match self.page.delete(&slug, obj_str(&args, "project").as_deref()) {
            Ok(()) => Ok(serde_json::json!({"success": true})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── StorageService 도구 ───────────────────────────────────────────────────

pub struct ReadFileHandler {
    pub storage: Arc<StorageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ReadFileHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let path = obj_str(&args, "path").ok_or_else(|| "path 필수".to_string())?;
        let path = match firebat_core::utils::hub_context::confine_hub_path(&args, &path) {
            Ok(p) => p,
            Err(e) => return Ok(serde_json::json!({"success": false, "error": e})),
        };
        match self.storage.read(&path).await {
            Ok(content) => Ok(serde_json::json!({"success": true, "content": content})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct WriteFileHandler {
    pub storage: Arc<StorageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for WriteFileHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let path = obj_str(&args, "path").ok_or_else(|| "path 필수".to_string())?;
        let content = obj_str(&args, "content").ok_or_else(|| "content 필수".to_string())?;
        let path = match firebat_core::utils::hub_context::confine_hub_path(&args, &path) {
            Ok(p) => p,
            Err(e) => return Ok(serde_json::json!({"success": false, "error": e})),
        };
        match self.storage.write(&path, &content).await {
            Ok(()) => Ok(serde_json::json!({"success": true})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct DeleteFileHandler {
    pub storage: Arc<StorageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for DeleteFileHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        if let Some(r) = pending_or_passthrough(&args, "delete_file", |s| {
            format!("파일 삭제: {}", obj_str(s, "path").unwrap_or_default())
        }) {
            return Ok(r);
        }
        let path = obj_str(&args, "path").ok_or_else(|| "path 필수".to_string())?;
        let path = match firebat_core::utils::hub_context::confine_hub_path(&args, &path) {
            Ok(p) => p,
            Err(e) => return Ok(serde_json::json!({"success": false, "error": e})),
        };
        match self.storage.delete(&path).await {
            Ok(()) => Ok(serde_json::json!({"success": true})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct ListDirHandler {
    pub storage: Arc<StorageManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ListDirHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let path = obj_str(&args, "path").unwrap_or_else(|| ".".to_string());
        let path = match firebat_core::utils::hub_context::confine_hub_path(&args, &path) {
            Ok(p) => p,
            Err(e) => return Ok(serde_json::json!({"success": false, "error": e})),
        };
        match self.storage.list_dir(&path).await {
            Ok(entries) => {
                let json: Vec<Value> = entries
                    .into_iter()
                    .map(|e| serde_json::json!({"name": e.name, "isDirectory": e.is_directory}))
                    .collect();
                Ok(serde_json::json!({"success": true, "data": json}))
            }
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── ModuleService 도구 (execute = 사용자 정의 모듈) ──────────────────────────

pub struct ExecuteHandler {
    pub module: Arc<ModuleManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ExecuteHandler {
    /// The module this call targets, so the shared gates read the same declarations they read for
    /// `run_module_action`. Returning None here meant a user module's `grounding` was never
    /// checked and its declarations were never even loaded — the gate defaulted to "declared
    /// nothing" for a module nobody had asked about.
    fn target_module(&self, args: &Value) -> Option<String> {
        let path = obj_str(args, "path")?;
        ModuleManager::module_name_of_user_path(&path).map(String::from)
    }

    async fn call(&self, args: Value) -> Result<Value, String> {
        let path = obj_str(&args, "path").ok_or_else(|| "path 필수".to_string())?;
        // execute = user/modules only (system modules via sysmod_*). Same confine as file tools —
        // blocks executing module source under system/ etc. (admin → user/ zone, hub → session jail).
        let path = match firebat_core::utils::hub_context::confine_hub_path(&args, &path) {
            Ok(p) => p,
            Err(e) => return Ok(serde_json::json!({"success": false, "error": e})),
        };
        let input = args
            .get("inputData")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        if input.is_object() && input.as_object().map(|m| m.is_empty()).unwrap_or(false) {
            return Ok(serde_json::json!({"success": false, "error": "inputData 빈 객체 금지 — 모듈 입력 필드를 채우십시오. get_action_schema(module, action) 가 목록을 줍니다."}));
        }
        // Mirrors the core handler: a `user/modules/<name>` path is the same call as
        // run_module_action on that name, so it takes the same rung (is_enabled, input
        // validation, auto-cache, declared timeout) instead of going straight to the sandbox.
        match self
            .module
            .execute_module_path(
                &path,
                &input,
                &firebat_core::ports::SandboxExecuteOpts::default(),
            )
            .await
        {
            Ok(output) => Ok(if output.success {
                firebat_core::utils::module_envelope::success_envelope(output.data)
            } else {
                serde_json::json!({"success": false, "error": output.error.unwrap_or_default()})
            }),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── ScheduleService 도구 ──────────────────────────────────────────────────

pub struct ScheduleTaskHandler {
    pub schedule: Arc<ScheduleManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ScheduleTaskHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        if let Some(r) = pending_or_passthrough(&args, "schedule_task", |s| {
            let title = obj_str(s, "title").unwrap_or_else(|| "(제목 없음)".to_string());
            let when = obj_str(s, "cronTime")
                .or_else(|| obj_str(s, "runAt"))
                .or_else(|| {
                    s.get("delaySec")
                        .and_then(|v| v.as_i64())
                        .map(|d| format!("{}초 후", d))
                })
                .unwrap_or_default();
            format!("예약 등록: {} ({})", title, when)
        }) {
            return Ok(r);
        }
        let job_id = obj_str(&args, "jobId").unwrap_or_default();
        let target_path = obj_str(&args, "targetPath").unwrap_or_default();
        let opts: CronScheduleOptions = serde_json::from_value(args.clone()).unwrap_or_default();
        match self.schedule.schedule(&job_id, &target_path, opts).await {
            Ok(()) => Ok(serde_json::json!({"success": true, "jobId": job_id})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// cron(스케줄) 도메인 — ScheduleManager 백엔드. ToolManager(register_schedule_tools) 와 동일 이름.
// 도메인 구분: **cron = 스케줄**(예약·반복) ↔ **task = 파이프라인**(run_task, 즉시 1회).
// 옛 이름 cancel_task/list_tasks 는 ScheduleManager 백엔드인데 task 와 혼동돼 cron 이름으로 통일.
pub struct CancelCronJobHandler {
    pub schedule: Arc<ScheduleManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for CancelCronJobHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        if let Some(r) = pending_or_passthrough(&args, "cancel_cron_job", |s| {
            format!("예약 해제: {}", obj_str(s, "jobId").unwrap_or_default())
        }) {
            return Ok(r);
        }
        let job_id = obj_str(&args, "jobId").ok_or_else(|| "jobId 필수".to_string())?;
        let owner = obj_str(&args, "owner").filter(|s| !s.is_empty()); // latent 방어 — admin=None=무검사, hub=자기 잡만
        match self.schedule.cancel_owned(&job_id, owner.as_deref()).await {
            Ok(true) => Ok(serde_json::json!({"success": true})),
            Ok(false) => Ok(serde_json::json!({"success": false, "error": format!("cron 잡 {} 미등록", job_id)})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct ListCronJobsHandler {
    pub schedule: Arc<ScheduleManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ListCronJobsHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // hub 면 주입된 owner 로 스코프(args-based) — owner 버리고 list() 호출해 전 테넌트 크론 노출하던 누수(CRON-2) fix
        let owner = args.get("owner").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        let jobs = match owner { Some(o) => self.schedule.list_by_owner(Some(o)), None => self.schedule.list() };
        Ok(serde_json::json!({"success": true, "data": jobs}))
    }
}

pub struct RunCronJobHandler {
    pub schedule: Arc<ScheduleManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for RunCronJobHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let job_id = obj_str(&args, "jobId").ok_or_else(|| "jobId 필수".to_string())?;
        let owner = obj_str(&args, "owner").filter(|s| !s.is_empty()); // latent 방어 — admin=None=무검사, hub=자기 잡만
        match self.schedule.trigger_now_owned(&job_id, owner.as_deref()).await {
            Ok(()) => Ok(serde_json::json!({"success": true})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── TaskService 도구 (run_task = 파이프라인 즉시 실행) ────────────────────

pub struct RunTaskHandler {
    pub task: Arc<TaskManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for RunTaskHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let pipeline = args.get("pipeline").cloned().unwrap_or(Value::Array(vec![]));
        let steps: Vec<PipelineStep> =
            serde_json::from_value(pipeline).map_err(|e| format!("pipeline: {e}"))?;
        let result = self.task.execute_pipeline(&steps).await;
        Ok(if result.success {
            serde_json::json!({"success": true, "data": result.data})
        } else {
            serde_json::json!({"success": false, "error": result.error.unwrap_or_default()})
        })
    }
}

// ── SysmodCache drill-in 도구 (cache_read / cache_grep / cache_aggregate / cache_drop) ──
// 큰 sysmod 응답(yfinance/한투/키움/DART 시계열)의 `_cacheKey` 부분 조회.
// ToolManager(tool_registry.rs::register_cache_tools, API 모델용)와 동일 동작 — CLI(hosted MCP)
// 모델도 tools/list 로 보고 직접 호출하도록 MCP 레이어에도 등록. (옛 ToolManager 에만 있어
// CLI 가 execute/run_task 로 우회하다 실패하던 것 정정.)

pub struct CacheReadHandler {
    pub cache: Arc<SysmodCacheAdapter>,
}
#[async_trait::async_trait]
impl McpToolHandler for CacheReadHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let key = obj_str(&args, "cacheKey").ok_or_else(|| "cache_read: cacheKey 필수".to_string())?;
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
        self.cache.read(&key, offset, limit)
    }
}

pub struct CacheGrepHandler {
    pub cache: Arc<SysmodCacheAdapter>,
}
#[async_trait::async_trait]
impl McpToolHandler for CacheGrepHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let key = obj_str(&args, "cacheKey").ok_or_else(|| "cache_grep: cacheKey 필수".to_string())?;
        let field = obj_str(&args, "field").ok_or_else(|| "cache_grep: field 필수".to_string())?;
        let op = obj_str(&args, "op").ok_or_else(|| "cache_grep: op 필수".to_string())?;
        let value = args
            .get("value")
            .cloned()
            .ok_or_else(|| "cache_grep: value 필수".to_string())?;
        self.cache.grep(&key, &field, &op, &value)
    }
}

pub struct CacheAggregateHandler {
    pub cache: Arc<SysmodCacheAdapter>,
}
#[async_trait::async_trait]
impl McpToolHandler for CacheAggregateHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let key = obj_str(&args, "cacheKey").ok_or_else(|| "cache_aggregate: cacheKey 필수".to_string())?;
        let field = obj_str(&args, "field").ok_or_else(|| "cache_aggregate: field 필수".to_string())?;
        let op = obj_str(&args, "op").ok_or_else(|| "cache_aggregate: op 필수".to_string())?;
        self.cache.aggregate(&key, &field, &op)
    }
}

pub struct CacheDropHandler {
    pub cache: Arc<SysmodCacheAdapter>,
}
#[async_trait::async_trait]
impl McpToolHandler for CacheDropHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let key = obj_str(&args, "cacheKey").ok_or_else(|| "cache_drop: cacheKey 필수".to_string())?;
        self.cache
            .drop_key(&key)
            .map(|_| serde_json::json!({"success": true}))
    }
}

// ── SecretService / McpService 도구 ───────────────────────────────────────

pub struct RequestSecretHandler {
    pub secret: Arc<SecretManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for RequestSecretHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let name = obj_str(&args, "name").ok_or_else(|| "name 필수".to_string())?;
        // Return presence only — never the secret VALUE into the AI context (prompt-injection
        // exfil risk). Modules receive secrets via sandbox env injection, not through the AI.
        let present = !self.secret.get_user(&name).unwrap_or_default().is_empty();
        Ok(serde_json::json!({"success": true, "name": name, "present": present}))
    }
}

pub struct McpCallHandler {
    pub mcp: Arc<McpManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for McpCallHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let server = obj_str(&args, "server").ok_or_else(|| "server 필수".to_string())?;
        let tool = obj_str(&args, "tool").ok_or_else(|| "tool 필수".to_string())?;
        let tool_args = args
            .get("arguments")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        match self.mcp.call_tool(&server, &tool, &tool_args).await {
            Ok(v) => Ok(serde_json::json!({"success": true, "data": v})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── EntityService / EpisodicService 도구 (Recall) ──────────────────

pub struct SaveEntityHandler {
    pub entity: Arc<EntityManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SaveEntityHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let input = SaveEntityInput {
            name: obj_str(&args, "name").ok_or_else(|| "name 필수".to_string())?,
            // Entity type is dormant/optional (name is the identity) — match the FC save_entity
            // tool + advertised schema (name-only). Older code forced it, breaking name-only saves.
            entity_type: obj_str(&args, "type")
                .or_else(|| obj_str(&args, "entityType"))
                .unwrap_or_default(),
            aliases: args
                .get("aliases")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            metadata: args.get("metadata").cloned(),
            source_conv_id: obj_str(&args, "sourceConvId"),
            dedup_threshold: Some(0.92),
            owner: obj_str(&args, "owner"),
        };
        match self.entity.save_entity(input).await {
            Ok((id, created)) => Ok(serde_json::json!({"success": true, "id": id, "created": created})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct SaveEntityFactHandler {
    pub entity: Arc<EntityManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SaveEntityFactHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let input = SaveFactInput {
            entity_id: obj_i64(&args, "entityId").ok_or_else(|| "entityId 필수".to_string())?,
            content: obj_str(&args, "content").ok_or_else(|| "content 필수".to_string())?,
            fact_type: obj_str(&args, "factType"),
            occurred_at: obj_i64(&args, "occurredAt"),
            tags: args
                .get("tags")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            source_conv_id: obj_str(&args, "sourceConvId"),
            ttl_days: obj_i64(&args, "ttlDays"),
            dedup_threshold: args.get("dedupThreshold").and_then(|v| v.as_f64()),
            owner: obj_str(&args, "owner"),
            supersede: args.get("supersede").and_then(|v| v.as_bool()).unwrap_or(false),
            explicit: args.get("explicit").and_then(|v| v.as_bool()).unwrap_or(false),
            confidence: args.get("confidence").and_then(|v| v.as_f64()),
        };
        match self.entity.save_fact(input).await {
            Ok((id, skipped, sim)) => Ok(serde_json::json!({
                "success": true, "id": id, "skipped": skipped, "similarity": sim
            })),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct SearchEntitiesHandler {
    pub entity: Arc<EntityManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SearchEntitiesHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let opts: EntitySearchOpts =
            serde_json::from_value(args).map_err(|e| format!("search_entities args: {e}"))?;
        match self.entity.search_entities(opts).await {
            Ok(list) => Ok(serde_json::json!({"success": true, "data": list})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct SearchEntityFactsHandler {
    pub entity: Arc<EntityManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SearchEntityFactsHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let opts: FactSearchOpts =
            serde_json::from_value(args).map_err(|e| format!("search_facts args: {e}"))?;
        match self.entity.search_facts(opts).await {
            Ok(list) => Ok(serde_json::json!({"success": true, "data": list})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct EntityTimelineHandler {
    pub entity: Arc<EntityManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for EntityTimelineHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let entity_id = obj_i64(&args, "entityId").ok_or_else(|| "entityId 필수".to_string())?;
        let opts: TimelineOpts =
            serde_json::from_value(args).unwrap_or_else(|_| TimelineOpts::default());
        match self.entity.get_entity_timeline(entity_id, opts) {
            Ok(list) => Ok(serde_json::json!({"success": true, "data": list})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct SaveEventHandler {
    pub episodic: Arc<EpisodicManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SaveEventHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let input = SaveEventInput {
            event_type: obj_str(&args, "type")
                .or_else(|| obj_str(&args, "eventType"))
                .ok_or_else(|| "type 필수".to_string())?,
            title: obj_str(&args, "title").ok_or_else(|| "title 필수".to_string())?,
            description: obj_str(&args, "description"),
            who: obj_str(&args, "who"),
            context: args.get("context").cloned(),
            occurred_at: obj_i64(&args, "occurredAt"),
            entity_ids: args
                .get("entityIds")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            source_conv_id: obj_str(&args, "sourceConvId"),
            ttl_days: obj_i64(&args, "ttlDays"),
            dedup_threshold: args.get("dedupThreshold").and_then(|v| v.as_f64()),
            owner: obj_str(&args, "owner"),
            explicit: args.get("explicit").and_then(|v| v.as_bool()).unwrap_or(false),
            confidence: args.get("confidence").and_then(|v| v.as_f64()),
        };
        match self.episodic.save_event(input).await {
            Ok((id, skipped, sim)) => Ok(serde_json::json!({
                "success": true, "id": id, "skipped": skipped, "similarity": sim
            })),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct SearchEventsHandler {
    pub episodic: Arc<EpisodicManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SearchEventsHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let opts: EventSearchOpts =
            serde_json::from_value(args).map_err(|e| format!("search_events args: {e}"))?;
        match self.episodic.search_events(opts).await {
            Ok(list) => Ok(serde_json::json!({"success": true, "data": list})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

pub struct ListRecentEventsHandler {
    pub episodic: Arc<EpisodicManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ListRecentEventsHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let opts: ListRecentOpts =
            serde_json::from_value(args).unwrap_or_else(|_| ListRecentOpts::default());
        match self.episodic.list_recent_events(opts) {
            Ok(list) => Ok(serde_json::json!({"success": true, "data": list})),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── ConversationService 도구 ──────────────────────────────────────────────

pub struct SearchHistoryHandler {
    pub conversation: Arc<ConversationManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SearchHistoryHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let owner = obj_str(&args, "owner").unwrap_or_else(|| "admin".to_string());
        let query = obj_str(&args, "query").ok_or_else(|| "query 필수".to_string())?;
        let opts = SearchHistoryOpts {
            current_conv_id: obj_str(&args, "currentConvId"),
            // Mirrors the core handler: an explicit search hides nothing. Only the ambient recall
            // path excludes, because it already prepends that conversation in full.
            exclude_conv_id: None,
            limit: obj_i64(&args, "limit").map(|v| v as usize),
            within_days: obj_i64(&args, "withinDays"),
            min_score: args.get("minScore").and_then(|v| v.as_f64()).map(|v| v as f32),
            include_blocks: obj_bool(&args, "includeBlocks").unwrap_or(false),
        };
        match self.conversation.search_history(&owner, &query, opts).await {
            // Same shaping helper as the core-side handler — the pointer the result carries must not
            // differ between the two transports.
            Ok(matches) => Ok(serde_json::json!({
                "success": true,
                "data": firebat_core::managers::conversation::describe_history_matches(matches),
            })),
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

/// The two steps above `search_history`. That tool matches a single message, so a hit inside a long
/// exchange came back as an isolated fragment with no way to widen. These mirror the core-side
/// handlers exactly (see `register_conversation_tools`) — no drift between the FC and MCP paths.
pub struct ListConversationsHandler {
    pub conversation: Arc<ConversationManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ListConversationsHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let owner = obj_str(&args, "owner").unwrap_or_else(|| "admin".to_string());
        let limit = obj_i64(&args, "limit").map(|v| v as usize).unwrap_or(30).clamp(1, 200);
        let since = firebat_core::utils::time::parse_time_bound(args.get("since"));
        let until = firebat_core::utils::time::parse_time_bound(args.get("until"));
        let mut rows = self.conversation.list(&owner);
        let total_all = rows.len();
        rows.retain(|c| {
            since.map(|s| c.updated_at >= s).unwrap_or(true)
                && until.map(|u| c.updated_at < u).unwrap_or(true)
        });
        rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let matched = rows.len();
        rows.truncate(limit);
        Ok(serde_json::json!({
            "success": true,
            // Both counts, so a narrow window does not read as "this is all there is".
            "data": {
                "total": total_all,
                "matched": matched,
                "returned": rows.len(),
                "conversations": rows,
            },
        }))
    }
}

pub struct ReadConversationHandler {
    pub conversation: Arc<ConversationManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ReadConversationHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let owner = obj_str(&args, "owner").unwrap_or_else(|| "admin".to_string());
        let conv_id = obj_str(&args, "convId")
            .or_else(|| obj_str(&args, "conversationId"))
            .ok_or_else(|| {
                firebat_core::i18n::t("core.error.tool.conversation_id_required", None, &[])
            })?;
        let from = obj_i64(&args, "from").unwrap_or(0).max(0) as usize;
        let to = obj_i64(&args, "to").filter(|v| *v >= 0).map(|v| v as usize);
        let max_chars = obj_i64(&args, "maxChars")
            .map(|v| v as usize)
            .unwrap_or(12_000)
            .clamp(500, 60_000);
        let include_blocks = obj_bool(&args, "includeBlocks").unwrap_or(false);
        match self
            .conversation
            .read_messages(&owner, &conv_id, from, to, max_chars, include_blocks)
        {
            Some(window) => Ok(serde_json::json!({"success": true, "data": window})),
            None => Ok(serde_json::json!({
                "success": false,
                "error": firebat_core::i18n::t(
                    "core.error.tool.conversation_not_found",
                    None,
                    &[("id", conv_id.as_str())],
                ),
            })),
        }
    }
}

// 라이브러리(업로드 자료) 검색 — E5(dense) + BM25(sparse) 하이브리드. AI 가 직접 호출해
// 질의를 다듬고 재검색할 수 있는 도구 (자동 주입과 별개로 AI 가 E5 를 능동 제어).
pub struct SearchLibraryHandler {
    pub library: Arc<LibraryManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for SearchLibraryHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let owner = obj_str(&args, "owner").unwrap_or_else(|| "admin".to_string());
        let query = obj_str(&args, "query").ok_or_else(|| "query 필수".to_string())?;
        let limit = obj_i64(&args, "limit").map(|v| v as usize).unwrap_or(5).clamp(1, 20);
        // referenceIds — 특정 자료 그룹만 검색 (빈 배열/미지정 = owner 전체 Reference).
        let reference_ids: Vec<String> = args
            .get("referenceIds")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        // 본인(owner) 자료 검색
        let mut hits = match self.library.search_scoped(&owner, &reference_ids, &query, limit).await {
            Ok(h) => h,
            Err(e) => return Ok(serde_json::json!({"success": false, "error": e})),
        };
        // hub 위젯 — AI 가 특정 referenceIds 를 안 고른 경우, admin 이 이 hub 에 공유한 reference(allowed_references)도
        // 합쳐 검색 (위젯 챗봇이 admin 지식베이스로도 답하도록). FC 경로(ai.rs reference_filter)와 패리티.
        // referenceIds 를 명시했으면 그 의도 존중(추가 안 함). 본인 ∪ 공유 병합 후 점수순 truncate.
        if reference_ids.is_empty() {
            if let Some(allowed) = firebat_core::utils::hub_context::active_allowed_references() {
                let extra: Vec<String> = allowed.into_iter().filter(|r| !r.is_empty()).collect();
                if !extra.is_empty() {
                    if let Ok(shared) = self.library.search(&owner, &extra, &query, limit).await {
                        hits.extend(shared);
                        hits.sort_by(|a, b| {
                            b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)
                        });
                        hits.truncate(limit);
                    }
                }
            }
        }
        if hits.is_empty() {
            Ok(serde_json::json!({
                "success": true,
                "data": [],
                "hint": "매치된 자료가 없습니다. 동의어·핵심 명사·상위어 등 다른 키워드로 재검색하거나, referenceIds 를 비워 전체 자료를 검색해 보세요."
            }))
        } else {
            Ok(serde_json::json!({"success": true, "data": hits}))
        }
    }
}

// ── MediaService 도구 (image_gen 비동기) ──────────────────────────────────

pub struct ImageGenHandler {
    pub media: Arc<MediaManager>,
    pub module: Arc<ModuleManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for ImageGenHandler {
    /// The same routing as the FC handler (`image_gen_call`) — the capability order decides who
    /// answers, so the two paths cannot disagree about where a picture is made.
    async fn call(&self, args: Value) -> Result<Value, String> {
        match firebat_core::tool_registry::image_gen_call(&self.media, &self.module, &args).await {
            Ok(mut v) => {
                v["success"] = Value::Bool(true);
                Ok(v)
            }
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// regenerate_image — ToolManager(register_media_tools) 와 같은 MediaManager 위임.
// (search_media explicit 핸들러는 폐기 — 시맨틱 카탈로그 판이 auto-sync 프록시로 노출, 2026-07-07.)
pub struct RegenerateImageHandler {
    pub media: Arc<MediaManager>,
}
#[async_trait::async_trait]
impl McpToolHandler for RegenerateImageHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let slug = obj_str(&args, "slug").ok_or_else(|| "slug 필수".to_string())?;
        // hubOwner (injected for hub turns) → regenerate_image_owned scopes to user/hub/<id>/media/ +
        // re-saves into the same hub scope. admin (None) = unscoped. Closes the cross-tenant regen leak.
        match self.media.regenerate_image_owned(&slug, obj_str(&args, "hubOwner").as_deref()).await {
            Ok((result, regen_from)) => {
                let mut value = serde_json::to_value(&result).unwrap_or_default();
                if let serde_json::Value::Object(ref mut map) = value {
                    map.insert("regenFrom".to_string(), serde_json::Value::String(regen_from));
                }
                Ok(serde_json::json!({"success": true, "data": value}))
            }
            Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
        }
    }
}

// ── AI 메타 도구 (suggest / propose_plan / network_request) ───────────────

pub struct SuggestHandler;
#[async_trait::async_trait]
impl McpToolHandler for SuggestHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // suggest 도구 — args.suggestions 그대로 echo (Frontend 가 UI suggestion 칩 렌더).
        Ok(serde_json::json!({"success": true, "suggestions": args.get("suggestions").cloned().unwrap_or(Value::Array(vec![]))}))
    }
}

pub struct ProposePlanHandler;
#[async_trait::async_trait]
impl McpToolHandler for ProposePlanHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // 실행 본체는 core plan_store 단일 소스 (ToolManager FC 경로와 공유 → drift 차단).
        Ok(firebat_core::utils::plan_store::build_propose_plan_result(&args))
    }
}

pub struct NetworkRequestHandler {
    pub network: Arc<dyn firebat_core::ports::INetworkPort>,
    /// A fetched page is a document — same choke point as a module result, same Arc as the
    /// `cache_*` tools so the key resolves. See `firebat_core::utils::auto_cache`.
    pub cache: Arc<SysmodCacheAdapter>,
}
#[async_trait::async_trait]
impl McpToolHandler for NetworkRequestHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        let url = obj_str(&args, "url").ok_or_else(|| "url 필수".to_string())?;
        // SSRF guard — block internal/private/metadata targets (prompt-injection defense).
        if let Some(reason) = firebat_core::utils::net_guard::is_blocked_fetch_url(&url) {
            tracing::warn!(target: "network", url = %url, %reason, "[network_request] SSRF blocked");
            return Ok(serde_json::json!({"success": false, "error": format!("network_request blocked ({reason}) — internal/private addresses are not allowed")}));
        }
        let method = obj_str(&args, "method").unwrap_or_else(|| "GET".to_string());
        let headers: Option<std::collections::HashMap<String, String>> = args
            .get("headers")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let body = args.get("body").cloned();
        let timeout_ms = obj_i64(&args, "timeoutMs").unwrap_or(30_000) as u64;
        tracing::info!(
            target: "network",
            url = %url,
            method = %method,
            timeout_ms = timeout_ms,
            "[network_request] start"
        );
        let req = firebat_core::ports::NetworkRequest {
            url: url.clone(),
            method: method.clone(),
            headers,
            body,
            timeout_ms,
        };
        match self.network.fetch(req).await {
            Ok(resp) => {
                let body_size = match &resp.body {
                    serde_json::Value::String(s) => s.len(),
                    other => other.to_string().len(),
                };
                tracing::info!(
                    target: "network",
                    url = %url,
                    status = resp.status,
                    ok = resp.ok,
                    body_size = body_size,
                    "[network_request] response received"
                );
                let data = firebat_core::utils::auto_cache::apply_auto_cache(
                    serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null),
                    &self.cache,
                    "network",
                    "request",
                );
                Ok(serde_json::json!({"success": true, "data": data}))
            }
            Err(e) => {
                tracing::warn!(target: "network", url = %url, error = %e, "[network_request] failed");
                Ok(serde_json::json!({"success": false, "error": e}))
            }
        }
    }
}

/// 모든 builtin 도구 일괄 등록. 옛 mcp/internal-server.ts 의 30+ server.tool 1:1 port.
pub struct BuiltinDeps {
    pub page: Arc<PageManager>,
    pub storage: Arc<StorageManager>,
    pub module: Arc<ModuleManager>,
    pub schedule: Arc<ScheduleManager>,
    pub task: Arc<TaskManager>,
    pub secret: Arc<SecretManager>,
    pub mcp: Arc<McpManager>,
    pub entity: Arc<EntityManager>,
    pub episodic: Arc<EpisodicManager>,
    pub conversation: Arc<ConversationManager>,
    pub media: Arc<MediaManager>,
    pub library: Arc<LibraryManager>,
    pub network: Arc<dyn firebat_core::ports::INetworkPort>,
    /// sysmod 자동캐시 drill-in (cache_read / cache_grep / cache_aggregate / cache_drop).
    /// sandbox 가 큰 응답을 저장한 것과 동일 Arc 여야 cacheKey 가 맞는다.
    pub cache: Arc<SysmodCacheAdapter>,
    /// Stage 2 auto-sync — ToolManager(core) 카탈로그를 iterate 해 MCP 에 빠진 도구를 자동 노출.
    /// 새 core 도구 추가 시 register_core_tools 한 곳만 등록하면 hosted MCP 에도 자동 반영(drift 차단).
    pub tool_manager: Arc<ToolManager>,
}

/// Stage 2 — ToolManager(core) 카탈로그 위임 핸들러. MCP 에 명시 핸들러 없는 core 도구를 자동 노출.
/// 기존 명시 핸들러(bespoke pending 요약·envelope 보유)는 그대로 보존되고, 본 핸들러는 그 외
/// (주로 read-only/meta) 도구 전용 — 새 core 도구 추가 시 register_core_tools 한 곳만 등록하면
/// hosted MCP tools/list 에도 자동 반영(drift 차단).
pub struct ToolManagerProxyHandler {
    pub tool_manager: Arc<ToolManager>,
    pub name: String,
}
#[async_trait::async_trait]
impl McpToolHandler for ToolManagerProxyHandler {
    async fn call(&self, args: Value) -> Result<Value, String> {
        // hub visitor 가드 — read-only allow 규칙은 core 단일 소스(ai.rs FC 경로와 공유).
        // auto-sync 대상은 context 주입 불요한 read-only/meta 도구 — 인자 주입(hub_owner 등)이 필요한
        // 도구는 명시 핸들러로 등록해야 하며 auto-sync 대상이 아니다(아래 register 루프 skip 로직 참고).
        if firebat_core::utils::hub_context::is_hub_context_active()
            && !firebat_core::utils::hub_context::is_hub_readonly_tool(&self.name)
            // Project Builder 빌드 도구(start_build/advance_build/cancel_build)도 허용 — 빌드 세션은
            // hubOwner 로 scope(start_build 핸들러 + inject_hub_owner) 라 visitor 격리. permits_tool 과 짝.
            && !firebat_core::utils::hub_context::is_hub_build_tool(&self.name)
        {
            return Ok(serde_json::json!({
                "success": false,
                "error": format!("이 hub 에서는 '{}' 도구 사용이 허용되지 않습니다.", self.name)
            }));
        }
        // ToolManager 핸들러는 raw 결과(success 필드 없음)를 반환할 수 있음 — CLI(cli_claude_code)가
        // tool_result 의 success 로 done/error 판정하므로 없으면 false 빨간 뱃지로 오인(cache_read 와 동류).
        // 성공 dispatch 면 success:true 보장(이미 있으면 보존). 객체 아니면 {success, data} 래핑.
        match self.tool_manager.dispatch(&self.name, &args).await {
            Ok(Value::Object(mut m)) => {
                m.entry("success".to_string()).or_insert(Value::Bool(true));
                Ok(Value::Object(m))
            }
            Ok(other) => Ok(serde_json::json!({ "success": true, "data": other })),
            Err(e) => Err(e),
        }
    }
}

/// auto-sync 제외 목록 — 다른 이름의 명시 핸들러가 이미 같은 기능 제공 시 추가(중복 방지).
/// (call_mcp_tool↔mcp_call 이름 통일 후 비어있음. ToolManager 와 MCP 가 mcp_call 로 일치.)
const AUTOSYNC_SKIP: &[&str] = &[];

pub async fn register_builtin_tools(state: &Arc<McpServerState>, deps: BuiltinDeps) {
    // Page
    // The machine schema comes from the core registry wherever a core definition exists. The
    // explicit registrations below used to carry hand-trimmed copies; a trimmed copy is a second
    // source, and today's measured cost was a model sending a shape the trimmed schema invited
    // and the parser refused (propose_plan, steps item type dropped in the copy).
    //
    // Descriptions used to be exempt from that, on the grounds that some were tuned for the
    // hosted-MCP surface. Measured 2026-08-15: `suggest` published 967 chars of chip contract
    // here and 45 chars in the core registry — "suggestions = 짧은 문자열 배열" — so on the FC
    // path the model was told the toggle and input forms do not exist. That is not tuning, that
    // is one surface not knowing what the other offers. Descriptions single-source too; the
    // literal stays only as the fallback for a tool the core registry does not define.
    let core_defs: std::collections::HashMap<String, (String, serde_json::Value)> = deps
        .tool_manager
        .list(&ToolListFilter { source: Some("core".to_string()), name_prefix: None })
        .into_iter()
        .map(|d| (d.name, (d.description, d.parameters)))
        .collect();
    let core_schema = |name: &str, fallback: serde_json::Value| -> serde_json::Value {
        core_defs.get(name).map(|(_, p)| p.clone()).unwrap_or(fallback)
    };
    let core_desc = |name: &str, fallback: &str| -> String {
        core_defs.get(name).map(|(d, _)| d.clone()).filter(|d| !d.is_empty()).unwrap_or_else(|| fallback.to_string())
    };

    state.register(McpTool {
        name: "list_pages".into(),
        description: core_desc("list_pages", "전체 페이지 메타 목록 반환 (slug / status / project / updatedAt 등).").into(),
        input_schema: core_schema("list_pages", schema_object(serde_json::json!({}))),
        handler: Arc::new(ListPagesHandler { page: deps.page.clone() }),
    }).await;
    state.register(McpTool {
        name: "get_page".into(),
        description: core_desc("get_page", "단일 페이지 전체 spec 조회. inputSchema: {slug}.").into(),
        input_schema: core_schema("get_page", schema_object(serde_json::json!({"slug": {"type": "string"}}))),
        handler: Arc::new(GetPageHandler { page: deps.page.clone() }),
    }).await;
    state.register(McpTool {
        name: "save_page".into(),
        description: core_desc("save_page", "페이지 spec 저장 (생성/덮어쓰기). inputSchema: {slug, spec, status?, project?, visibility?, password?}. spec.body 에 module 블록({type:\"module\", props:{module, args?, when:\"publish\"|\"request\"}})을 넣으면 저장 시 서버가 그 모듈(config 에 pageBinding 선언된 모듈만)을 실행해 결과 블록을 _baked 로 채운다 — 정기 갱신 페이지는 이 블록 + 크론 targetPath 'rebake:<slug>' 가 표준(SAVE_PAGE 파이프라인 재발행·agent 재발행 불필요). props 의 dataCacheKey 도 저장 시 실제 데이터로 구워진다(1회 스냅샷 — 갱신은 안 됨).").into(),
        input_schema: core_schema("save_page", schema_object(serde_json::json!({
            "slug": {"type": "string"},
            "spec": firebat_core::managers::page::PageManager::page_spec_schema(),
            "status": {"type": "string"},
            "project": {"type": "string"},
            "visibility": {"type": "string"},
            "password": {"type": "string"}
        }))),
        handler: Arc::new(SavePageHandler { page: deps.page.clone(), module_manager: deps.module.clone(), sysmod_cache: deps.cache.clone() }),
    }).await;
    state.register(McpTool {
        name: "delete_page".into(),
        description: core_desc("delete_page", "페이지 삭제. inputSchema: {slug}.").into(),
        input_schema: core_schema("delete_page", schema_object(serde_json::json!({"slug": {"type": "string"}}))),
        handler: Arc::new(DeletePageHandler { page: deps.page }),
    }).await;

    // Storage
    state.register(McpTool {
        name: "read_file".into(),
        description: core_desc("read_file", "파일 내용 읽기. inputSchema: {path}.").into(),
        input_schema: core_schema("read_file", schema_object(serde_json::json!({"path": {"type": "string"}}))),
        handler: Arc::new(ReadFileHandler { storage: deps.storage.clone() }),
    }).await;
    state.register(McpTool {
        name: "write_file".into(),
        description: core_desc("write_file", "파일 생성/덮어쓰기. inputSchema: {path, content}.").into(),
        input_schema: core_schema("write_file", schema_object(serde_json::json!({"path": {"type": "string"}, "content": {"type": "string"}}))),
        handler: Arc::new(WriteFileHandler { storage: deps.storage.clone() }),
    }).await;
    state.register(McpTool {
        name: "delete_file".into(),
        description: core_desc("delete_file", "파일 삭제. inputSchema: {path}.").into(),
        input_schema: core_schema("delete_file", schema_object(serde_json::json!({"path": {"type": "string"}}))),
        handler: Arc::new(DeleteFileHandler { storage: deps.storage.clone() }),
    }).await;
    state.register(McpTool {
        name: "list_dir".into(),
        description: core_desc("list_dir", "디렉토리 항목 목록. inputSchema: {path}.").into(),
        input_schema: core_schema("list_dir", schema_object(serde_json::json!({"path": {"type": "string"}}))),
        handler: Arc::new(ListDirHandler { storage: deps.storage }),
    }).await;

    // Module
    state.register(McpTool {
        name: "execute".into(),
        description: core_desc("execute", "user/modules 사용자 정의 모듈을 경로로 실행합니다. 이름으로 부르는 쪽이 보통이며 그건 run_module_action({module, action}) 입니다 — 사용자·시스템 모듈 모두. inputSchema: {path, inputData}.").into(),
        input_schema: core_schema("execute", schema_object(serde_json::json!({
            "path": {"type": "string"},
            "inputData": {"type": "object"}
        }))),
        handler: Arc::new(ExecuteHandler { module: deps.module.clone() }),
    }).await;

    // Schedule / Task — trigger 시각은 cronTime/runAt/delaySec 중 직접 하나만 지정.
    // 옛에 mode field 가 있어 AI 가 `mode: "runAt"` 만 쓰고 실제 runAt 누락 → validator reject 반복.
    // core/src/tool_registry.rs 의 schedule_task schema 와 일관성 유지.
    state.register(McpTool {
        name: "schedule_task".into(),
        description: core_desc("schedule_task", "크론 / 일회성 작업 예약 — 특정 시각·주기에 작업을 자동 실행한다(스케줄). 단지 날짜·약속을 기록만 할 거면 sysmod_calendar(캘린더)를 써라. trigger 시각은 cronTime(반복: '0 8 * * *' 형태) / runAt(1회 ISO 8601 + timezone offset, 예: '2026-05-25T14:35:00+09:00') / delaySec(N초 후) 중 정확히 하나의 field 만 지정한다. 'mode' 같은 별도 field 는 넣지 마라 — schema 에 없다.").into(),
        input_schema: core_schema("schedule_task", schema_object(serde_json::json!({
            "jobId": {"type": "string", "description": "고유 job id (이미 있는 jobId 면 덮어쓰기)"},
            "targetPath": {"type": "string", "description": "executionMode=agent 면 'agent'. 인라인 파이프라인은 아래 pipeline 필드 사용(이때 targetPath 는 라벨). 'rebake:<slug>' = 그 페이지의 module 블록 바인딩을 재실행해 데이터만 갱신(LLM 0 — 정기 갱신 페이지의 표준)"},
            "cronTime": {"type": "string", "description": "반복 cron 표현식 (분 시 일 월 요일). 없으면 runAt/delaySec 중 하나 지정. 하루 여러 시각 = 한 잡으로: 분이 같으면 필드 리스트('0 8,20 * * *' = 08:00·20:00), 분이 다르면 '|' 로 표현식 병기('0 2 * * * | 55 16 * * *' = 02:00·16:55) — 별도 잡 분리 불필요"},
            "runAt": {"type": "string", "description": "1회 실행 ISO 8601 (반드시 timezone offset 포함, 예: +09:00)"},
            "delaySec": {"type": "integer", "description": "N 초 후 1회 실행"},
            "title": {"type": "string"},
            "executionMode": {"type": "string", "enum": ["pipeline", "agent"], "description": "매 trigger 같은 절차면 pipeline(권장 — 결정적, 런타임 LLM 0회 또는 합성 1회), 매 trigger 런타임 판단 필요하면 agent(매번 LLM 루프)"},
            "pipeline": firebat_core::managers::task::pipeline_param_schema(),
            "agentPrompt": {"type": "string", "description": "executionMode=agent 일 때 AI 가 매 trigger 받는 자연어 지시문"}
        }))),
        handler: Arc::new(ScheduleTaskHandler { schedule: deps.schedule.clone() }),
    }).await;
    // cron(스케줄) 도메인 — ToolManager 와 동일 이름. 옛 cancel_task/list_tasks 는 task(파이프라인)와
    // 혼동돼 cron 이름으로 통일 (둘 다 ScheduleManager 백엔드).
    state.register(McpTool {
        name: "cancel_cron_job".into(),
        description: core_desc("cancel_cron_job", "cron / 예약 잡 해제. inputSchema: {jobId}.").into(),
        input_schema: core_schema("cancel_cron_job", schema_object(serde_json::json!({"jobId": {"type": "string"}}))),
        handler: Arc::new(CancelCronJobHandler { schedule: deps.schedule.clone() }),
    }).await;
    state.register(McpTool {
        name: "list_cron_jobs".into(),
        description: core_desc("list_cron_jobs", "등록된 cron / 1회 예약 / delay 잡 목록.").into(),
        input_schema: core_schema("list_cron_jobs", schema_object(serde_json::json!({}))),
        handler: Arc::new(ListCronJobsHandler { schedule: deps.schedule.clone() }),
    }).await;
    state.register(McpTool {
        name: "run_cron_job".into(),
        description: core_desc("run_cron_job", "예약 작업 즉시 실행 (one-shot). inputSchema: {jobId}.").into(),
        input_schema: core_schema("run_cron_job", schema_object(serde_json::json!({"jobId": {"type": "string"}}))),
        handler: Arc::new(RunCronJobHandler { schedule: deps.schedule }),
    }).await;
    state.register(McpTool {
        name: "run_task".into(),
        description: core_desc("run_task", "파이프라인 즉시 실행 (예약 아님). inputSchema: {pipeline: [step, ...]}.").into(),
        input_schema: core_schema("run_task", schema_object(serde_json::json!({"pipeline": firebat_core::managers::task::pipeline_param_schema()}))),
        handler: Arc::new(RunTaskHandler { task: deps.task }),
    }).await;

    // SysmodCache drill-in — 큰 sysmod 응답의 `_cacheKey` 부분 조회 (yfinance/한투/키움/DART 시계열).
    state.register(McpTool {
        name: "cache_read".into(),
        description: core_desc("cache_read", "sysmod `_cacheKey` 의 records 페이지네이션 조회. 큰 시계열 응답에서 일부만 가져올 때 offset/limit 으로 자르기. inputSchema: {cacheKey, offset?, limit?}.").into(),
        input_schema: core_schema("cache_read", schema_object(serde_json::json!({
            "cacheKey": {"type": "string", "description": "sysmod 응답의 `_cacheKey` 값"},
            "offset": {"type": "integer", "description": "시작 인덱스 (기본 0)"},
            "limit": {"type": "integer", "description": "최대 행 수 (기본 50)"}
        }))),
        handler: Arc::new(CacheReadHandler { cache: deps.cache.clone() }),
    }).await;
    state.register(McpTool {
        name: "cache_grep".into(),
        description: core_desc("cache_grep", "Filter rows inside a cached sysmod result (`_cacheKey`) by condition — large results are cached instead of inlined, so use this to find matching rows without re-fetching. field=dot notation, op=eq/ne/gt/gte/lt/lte/contains/in. For rendering full data use dataCacheKey in the fence; for aggregates use cache_aggregate. Date ranges work: an ISO date or timestamp string (`2025-07-31`, `2026-07-31 09:00`) compares chronologically with gt/gte/lt/lte, so filter a period here instead of paging through offsets to find its boundaries. inputSchema: {cacheKey, field, op, value}.").into(),
        input_schema: core_schema("cache_grep", schema_object(serde_json::json!({
            "cacheKey": {"type": "string"},
            "field": {"type": "string", "description": "field path, dot notation"},
            "op": {"type": "string", "enum": ["eq", "ne", "gt", "gte", "lt", "lte", "contains", "in"]},
            "value": {"description": "비교값 (op 따라 타입 다름)"}
        }))),
        handler: Arc::new(CacheGrepHandler { cache: deps.cache.clone() }),
    }).await;
    state.register(McpTool {
        name: "cache_aggregate".into(),
        description: core_desc("cache_aggregate", "sysmod `_cacheKey` records 집계. op=count/sum/avg/min/max, field=숫자 필드 경로(count 는 무시). inputSchema: {cacheKey, field, op}.").into(),
        input_schema: core_schema("cache_aggregate", schema_object(serde_json::json!({
            "cacheKey": {"type": "string"},
            "field": {"type": "string", "description": "숫자 필드 경로 (점 표기)"},
            "op": {"type": "string", "enum": ["count", "sum", "avg", "min", "max"]}
        }))),
        handler: Arc::new(CacheAggregateHandler { cache: deps.cache.clone() }),
    }).await;
    state.register(McpTool {
        name: "cache_drop".into(),
        description: core_desc("cache_drop", "sysmod `_cacheKey` 캐시 삭제. inputSchema: {cacheKey}.").into(),
        input_schema: core_schema("cache_drop", schema_object(serde_json::json!({"cacheKey": {"type": "string"}}))),
        handler: Arc::new(CacheDropHandler { cache: deps.cache.clone() }),
    }).await;

    // Secret / Mcp
    state.register(McpTool {
        name: "request_secret".into(),
        description: core_desc("request_secret", "API 키/시크릿 조회 (등록 여부 + 값). inputSchema: {name}.").into(),
        input_schema: core_schema("request_secret", schema_object(serde_json::json!({"name": {"type": "string"}}))),
        handler: Arc::new(RequestSecretHandler { secret: deps.secret }),
    }).await;
    state.register(McpTool {
        name: "mcp_call".into(),
        description: core_desc("mcp_call", "외부 MCP 서버 도구 호출. inputSchema: {server, tool, arguments?}.").into(),
        input_schema: core_schema("mcp_call", schema_object(serde_json::json!({
            "server": {"type": "string"},
            "tool": {"type": "string"},
            "arguments": {"type": "object"}
        }))),
        handler: Arc::new(McpCallHandler { mcp: deps.mcp }),
    }).await;

    // Memory tier
    state.register(McpTool {
        name: "save_entity".into(),
        description: core_desc("save_entity", "Save the identity of a tracked subject — one thing you'll want to recall later. The `name` is the BARE NOUN for the thing itself (answers 'what is it?') — NOT what it's doing, its state, a plan/strategy/method applied to it, a time period, or any qualifier; those go in facts (save_entity_fact), never the name. Self-check: if the name reads as 'THING + descriptor', keep ONLY the thing as the entity and move the descriptor to a fact. Name + aliases is the dedup key — a qualifier baked into the name splits one subject into duplicates and breaks recall.").into(),
        input_schema: core_schema("save_entity", schema_object(serde_json::json!({
            "name": {"type":"string", "description": "Bare canonical noun for the subject itself — no method/strategy/status/time/attribute mixed in (those are facts). Stable across mentions (dedup key)."},
            "aliases": {"type":"array", "items": {"type":"string"}, "description": "Alternative forms of the same subject — abbreviations, codes/tickers, alternate spellings, language variants — so later mentions merge instead of duplicating."}
        }))),
        handler: Arc::new(SaveEntityHandler { entity: deps.entity.clone() }),
    }).await;
    state.register(McpTool {
        name: "save_entity_fact".into(),
        description: core_desc("save_entity_fact", "Record a durable statement about a tracked entity — something that stays true OUTSIDE this conversation (state, attribute, decision, position, goal). NEVER log conversation activity ('the user asked/requested X') — a fact must stand on its own later. Include figures/dates in content. factType groups the entity's facts: REUSE existing labels (see <TRACKED_ENTITIES>/timeline) so the same kind groups together. supersede=true when this is a NEW VALUE of a state the entity already has (old value retires into history). explicit=true ONLY when the user explicitly asked to remember. Numeric time-series (price history) do NOT belong here.").into(),
        input_schema: core_schema("save_entity_fact", schema_object(serde_json::json!({"entityId": {"type":"integer"}, "content": {"type":"string"}, "factType": {"type":"string"}, "supersede": {"type":"boolean"}, "explicit": {"type":"boolean"}}))),
        handler: Arc::new(SaveEntityFactHandler { entity: deps.entity.clone() }),
    }).await;
    state.register(McpTool {
        name: "search_entities".into(),
        description: core_desc("search_entities", "Search tracked entities (subjects the user asked to remember or the system observed — people, companies, stocks, projects) by name/alias/type, semantic. Use when the user references a subject you might already know. Next step: search_entity_facts / search_events. inputSchema: {query, type?, limit?}.").into(),
        input_schema: core_schema("search_entities", schema_object(serde_json::json!({}))),
        handler: Arc::new(SearchEntitiesHandler { entity: deps.entity.clone() }),
    }).await;
    state.register(McpTool {
        name: "search_entity_facts".into(),
        description: core_desc("search_entity_facts", "Search durable facts attached to entities (states, attributes, decisions — e.g. an average purchase price). Use to look up what is known about a subject BEFORE answering from memory; superseded/low-confidence facts are filtered automatically. inputSchema: {query, entityId?, factType?, limit?}.").into(),
        input_schema: core_schema("search_entity_facts", schema_object(serde_json::json!({}))),
        handler: Arc::new(SearchEntityFactsHandler { entity: deps.entity.clone() }),
    }).await;
    state.register(McpTool {
        name: "get_entity_timeline".into(),
        description: core_desc("get_entity_timeline", "Entity 의 사실 + 이벤트 시간순. inputSchema: {entityId, limit?, offset?, orderBy?}.").into(),
        input_schema: core_schema("get_entity_timeline", schema_object(serde_json::json!({"entityId": {"type":"integer"}}))),
        handler: Arc::new(EntityTimelineHandler { entity: deps.entity }),
    }).await;
    state.register(McpTool {
        name: "save_event".into(),
        description: core_desc("save_event", "Record something that happened (or is scheduled) in the WORLD at a point in time — a trade executed, a release/announcement, a decision the user made, a milestone. NEVER log conversation activity ('user asked about X') — requests/Q&A live in conversation history, not here. Reuse the same type for the same kind of occurrence; link entityIds. explicit=true only when the user explicitly asked to remember.").into(),
        input_schema: core_schema("save_event", schema_object(serde_json::json!({"type": {"type":"string"}, "title": {"type":"string"}, "entityIds": {"type":"array"}, "explicit": {"type":"boolean"}}))),
        handler: Arc::new(SaveEventHandler { episodic: deps.episodic.clone() }),
    }).await;
    state.register(McpTool {
        name: "search_events".into(),
        description: core_desc("search_events", "Search recorded events (things that happened or are scheduled in the world — announcements, fills, user life events). Use for when-did-X-happen questions about tracked subjects. inputSchema: {query, type?, entityId?, limit?}.").into(),
        input_schema: core_schema("search_events", schema_object(serde_json::json!({}))),
        handler: Arc::new(SearchEventsHandler { episodic: deps.episodic.clone() }),
    }).await;
    state.register(McpTool {
        name: "list_recent_events".into(),
        description: core_desc("list_recent_events", "최근 Event 목록. inputSchema: ListRecentOpts.").into(),
        input_schema: core_schema("list_recent_events", schema_object(serde_json::json!({}))),
        handler: Arc::new(ListRecentEventsHandler { episodic: deps.episodic }),
    }).await;

    // Conversation
    state.register(McpTool {
        name: "search_history".into(),
        description: core_desc("search_history", "Semantic search over prior conversations — matches ONE message per hit, so the \
            result is a fragment plus its convId/msgIdx. Read around a hit with read_conversation; \
            when hits are useless or empty, fall back to list_conversations. inputSchema: {owner?, \
            query, currentConvId?, limit?, withinDays?, minScore?, includeBlocks?}.").into(),
        input_schema: core_schema("search_history", schema_object(serde_json::json!({"query": {"type":"string"}}))),
        handler: Arc::new(SearchHistoryHandler { conversation: deps.conversation.clone() }),
    }).await;
    state.register(McpTool {
        name: "list_conversations".into(),
        description: core_desc("list_conversations", "List the caller's own chat sessions, newest first. A session holds many \
            messages and its title comes from the opening line, so it often does not name the \
            topic — narrow by time, then read the session. since/until accept YYYY-MM-DD (read as \
            UTC) or epoch ms; for a local-day window pass epoch ms. inputSchema: {owner?, limit?, \
            since?, until?}.").into(),
        input_schema: core_schema("list_conversations", schema_object(serde_json::json!({
            "limit": {"type": "integer"},
            "since": {"type": "string"},
            "until": {"type": "string"},
        }))),
        handler: Arc::new(ListConversationsHandler { conversation: deps.conversation.clone() }),
    }).await;
    state.register(McpTool {
        name: "read_conversation".into(),
        description: core_desc("read_conversation", "Read a range of messages from one session, in order. `to` is exclusive; omit \
            for the end. Long ranges stop at a character cap and report nextFrom. Text folds a \
            chart or table's rows to a marker like `[StockChart data 63행]`; includeBlocks returns \
            those rows as they were shown. inputSchema: {owner?, convId, from?, to?, maxChars?, \
            includeBlocks?}.").into(),
        input_schema: core_schema("read_conversation", schema_object(serde_json::json!({"convId": {"type":"string"}}))),
        handler: Arc::new(ReadConversationHandler { conversation: deps.conversation }),
    }).await;
    state.register(McpTool {
        name: "search_library".into(),
        description: core_desc("search_library", "라이브러리(업로드 자료) 검색 — E5(의미) + BM25(정확 토큰) 하이브리드. 질문이 업로드 자료와 관련될 가능성이 있으면 명시 지시 없이 호출하라. 결과가 비거나 부실하면 같은 쿼리 반복 대신 키워드를 바꿔 재검색. inputSchema: {query, owner?, referenceIds?, limit?}.").into(),
        input_schema: core_schema("search_library", schema_object(serde_json::json!({"query": {"type":"string"}}))),
        handler: Arc::new(SearchLibraryHandler { library: deps.library }),
    }).await;

    // Media
    // search_media 는 explicit 등록하지 않는다 — ToolManager 의 시맨틱 카탈로그 판
    // (register_discovery_search_tools)이 Stage 2 auto-sync 프록시로 노출된다. 여기 explicit
    // 로 두면 옛 substring 판이 이름을 선점해 FC↔MCP drift (2026-07-07 갓벽 sweep).
    state.register(McpTool {
        name: "regenerate_image".into(),
        description: core_desc("regenerate_image", "갤러리 이미지 재생성 — 기존 slug 의 prompt/model/size/aspectRatio 메타 그대로 재실행. inputSchema: {slug}.").into(),
        input_schema: core_schema("regenerate_image", schema_object(serde_json::json!({"slug": {"type": "string"}}))),
        handler: Arc::new(RegenerateImageHandler { media: deps.media.clone() }),
    }).await;
    state.register(McpTool {
        name: "image_gen".into(),
        description: core_desc("image_gen", "AI 이미지 생성 (비동기). 즉시 placeholder URL 반환, 백그라운드 완성. NOT for mathematical function graphs — the `function_plot` render component draws those exactly and instantly. inputSchema: GenerateImageInput.").into(),
        input_schema: core_schema("image_gen", schema_object(serde_json::json!({
            "prompt": {"type":"string"},
            "size": {"type":"string"},
            "quality": {"type":"string"},
            "model": {"type":"string"},
            "aspectRatio": {"type":"string"}
        }))),
        handler: Arc::new(ImageGenHandler { media: deps.media, module: deps.module.clone() }),
    }).await;

    // AI 메타
    state.register(McpTool {
        name: "suggest".into(),
        description: core_desc("suggest", "Present next-action suggestion chips. suggestions = array; each item is one of: a string (standalone shortcut chip — sends IMMEDIATELY on click, cannot combine with other groups), or {type:'toggle', label, options:[...], defaults?:[...], single?:bool} (a select group submitted together with the card's other groups via one Send button — multi-select by default; set single:true for a single-pick radio that STILL coexists with other groups under that one submit; options is REQUIRED and non-empty), or {type:'input', label, placeholder?} (free text, also part of the one submit). Pick the type per the choice: pick-many => toggle; exactly one-of-many that must coexist with other groups in a single submit => toggle with single:true; a standalone immediate shortcut (e.g. 'proceed with the recommendation') => string; open-ended => input. Do NOT hardcode single vs multi — judge by whether the choices can coexist. Applies to every suggest use, build steps included.").into(),
        input_schema: core_schema("suggest", schema_object(serde_json::json!({"suggestions": {"type":"array"}}))),
        handler: Arc::new(SuggestHandler),
    }).await;
    // The schema comes from the core registry, not a hand-typed summary. The trimmed copy here
    // said `steps: array` with no item type, so a model reading the machine schema — Codex —
    // sent `steps: ["sentence"]` as a perfectly schema-valid shape and was refused by the parser
    // (2026-08-06, twice in one afternoon). The prose said the item shape; the schema is what a
    // model believes. One source, no second drift.
    let plan_def = deps
        .tool_manager
        .list(&ToolListFilter {
            source: Some("core".to_string()),
            name_prefix: Some("propose_plan".to_string()),
        })
        .into_iter()
        .next();
    state.register(McpTool {
        name: "propose_plan".into(),
        description: plan_def
            .as_ref()
            .map(|d| d.description.clone())
            .unwrap_or_else(|| "복합 작업 계획 제안 + plan store 저장.".into()),
        input_schema: plan_def
            .map(|d| d.parameters)
            .unwrap_or_else(|| schema_object(serde_json::json!({"title": {"type":"string"}, "steps": {"type":"array"}}))),
        handler: Arc::new(ProposePlanHandler),
    }).await;
    state.register(McpTool {
        name: "network_request".into(),
        description: core_desc("network_request", "가벼운 HTTP 요청. inputSchema: {url, method?, headers?, body?, timeoutMs?}.").into(),
        input_schema: core_schema("network_request", schema_object(serde_json::json!({"url": {"type":"string"}}))),
        handler: Arc::new(NetworkRequestHandler {
            network: deps.network,
            cache: deps.cache.clone(),
        }),
    }).await;

    // ── Stage 2: ToolManager(core) 카탈로그 auto-sync ──
    // 위에서 명시 등록 안 된 core 도구(get_memory_stats / list_system_modules / consolidate_conversation
    // 등)를 ToolManagerProxyHandler 로 자동 노출. 명시 핸들러(bespoke pending 요약·envelope)가 있는
    // 도구는 이미 state 에 있어 건너뜀(보존). 새 core 도구 추가 시 register_core_tools 한 곳만 등록하면
    // 여기서 자동으로 hosted MCP tools/list 에 반영 → 한쪽만 등록하던 drift 원천 차단.
    let core_catalog = deps.tool_manager.list(&ToolListFilter {
        source: Some("core".to_string()),
        name_prefix: None,
    });
    for def in core_catalog {
        if AUTOSYNC_SKIP.contains(&def.name.as_str()) {
            continue;
        }
        if state.tools.read().await.contains_key(&def.name) {
            continue; // 명시 핸들러 우선
        }
        let name = def.name.clone();
        state
            .register(McpTool {
                name: def.name,
                description: def.description,
                input_schema: def.parameters,
                handler: Arc::new(ToolManagerProxyHandler {
                    tool_manager: deps.tool_manager.clone(),
                    name,
                }),
            })
            .await;
    }
}

/// MCP server 부팅 — port 바인딩 + axum serve.
/// FIREBAT_MCP_LISTEN env 으로 listen 주소 override (default 127.0.0.1:50052).
pub async fn serve(state: Arc<McpServerState>) -> Result<(), String> {
    let listen = std::env::var("FIREBAT_MCP_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:50052".to_string());
    let addr: SocketAddr = listen
        .parse()
        .map_err(|e| format!("FIREBAT_MCP_LISTEN 파싱 실패: {e}"))?;
    let router = build_router(state);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("MCP listener bind 실패 ({addr}): {e}"))?;
    tracing::info!(target: "mcp", "MCP HTTP server listening on {addr}");
    axum::serve(listener, router)
        .await
        .map_err(|e| format!("MCP serve failed: {e}"))?;
    Ok(())
}

// ════════════════════════════════════════════════════════════════════════════
// stdio MCP transport — 외부 사용자 진입용 (Claude desktop / Cursor / npm run mcp 등).
// JSON-RPC 2.0 over stdin/stdout. HTTP transport 와 같은 도구 registry 공유.
// ════════════════════════════════════════════════════════════════════════════

/// stdio MCP server 부팅 — Bearer token 검증 X (stdio 자체가 신뢰 경계 — 외부 사용자가 spawn).
/// 도구 호출 패턴은 HTTP 와 동일 (initialize / tools/list / tools/call).
pub async fn serve_stdio(state: Arc<McpServerState>) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    tracing::info!(target: "mcp", "MCP stdio server started");
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();

    while let Ok(Some(line)) = reader.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let err = JsonRpcError {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    error: JsonRpcErrorBody {
                        code: -32700,
                        message: format!("parse error: {e}"),
                        data: None,
                    },
                };
                write_stdio(&mut stdout, &err).await?;
                continue;
            }
        };
        if req.jsonrpc != "2.0" {
            let err = JsonRpcError {
                jsonrpc: "2.0",
                id: req.id.unwrap_or(Value::Null),
                error: JsonRpcErrorBody {
                    code: -32600,
                    message: "Invalid Request".to_string(),
                    data: None,
                },
            };
            write_stdio(&mut stdout, &err).await?;
            continue;
        }
        let id = req.id.clone().unwrap_or(Value::Null);
        let result = dispatch_method(&state, &req.method, &req.params).await;
        match result {
            Ok(Some(body)) => {
                let resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: body,
                };
                write_stdio(&mut stdout, &resp).await?;
            }
            Ok(None) => {
                // notifications (id 없음) — 응답 안 함.
            }
            Err((code, message)) => {
                let err = JsonRpcError {
                    jsonrpc: "2.0",
                    id,
                    error: JsonRpcErrorBody {
                        code,
                        message,
                        data: None,
                    },
                };
                write_stdio(&mut stdout, &err).await?;
            }
        }
    }
    Ok(())
}

async fn write_stdio<T: serde::Serialize>(
    stdout: &mut tokio::io::Stdout,
    payload: &T,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut buf = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    buf.push(b'\n');
    stdout.write_all(&buf).await.map_err(|e| e.to_string())?;
    stdout.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// HTTP 와 stdio 공통 method dispatch — JSON-RPC 처리 로직 단일 source.
async fn dispatch_method(
    state: &Arc<McpServerState>,
    method: &str,
    params: &Value,
) -> Result<Option<Value>, (i32, String)> {
    match method {
        "initialize" => Ok(Some(serde_json::json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "firebat", "version": env!("CARGO_PKG_VERSION") },
        }))),
        "tools/list" => {
            // stdio has one pseudo-token, so its scope is that one session — the same key the
            // gate uses on this path, so list and gate stay in step here too.
            let scope = tool_scope_key("stdio");
            let tools = state.tools.read().await;
            let mut items: Vec<ToolListItem> = Vec::with_capacity(tools.len());
            for t in tools.values() {
                if !is_tool_visible(state, &t.name) {
                    continue;
                }
                items.push(ToolListItem {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    input_schema: schema_for_scope(state, t, &scope).await,
                });
            }
            drop(tools);
            // 스펙이 SHOULD 로 요구하는 결정적 순서(2026-07-28). 이유가 우리 것이다 —
            // 목록이 매번 같아야 클라이언트가 캐시하고 프롬프트 프리픽스 캐시가 산다.
            // HashMap 순회는 프로세스마다 시드가 달라 재시작하면 순서가 바뀐다.
            items.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(Some(serde_json::json!({ "tools": items })))
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut args = params
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Object(Default::default()));
            inject_hub_owner(&mut args);
            if name.is_empty() {
                return Err((-32602, "missing 'name' parameter".to_string()));
            }
            let handler = {
                let tools = state.tools.read().await;
                tools.get(&name).map(|t| t.handler.clone())
            };
            let Some(handler) = handler else {
                // unknown tool — JSON-RPC error 대신 tool result (isError: true) 로 반환 (옛 HTTP path 와 동일).
                // CLI 자체 MCP loop 안에서 JSON-RPC error 는 LLM 에 명확히 전달되지 못해 hallucinate
                // 도구 (TaskCreate / TaskUpdate / task_create / add_task 등) retry 를 유발한다.
                let available_preview: Vec<String> = {
                    let tools = state.tools.read().await;
                    let mut keys: Vec<String> = tools.keys().cloned().collect();
                    keys.sort();
                    keys.into_iter().take(15).collect()
                };
                let msg = format!(
                    "'{}' 도구는 존재하지 않습니다. 작업 예약 = schedule_task / 즉시 실행 = run_task / plan 카드 = propose_plan. 'tools/list' 에 있는 도구만 사용하세요. 일부 사용 가능 도구: {}",
                    name,
                    available_preview.join(", ")
                );
                let text = serde_json::json!({ "error": msg }).to_string();
                return Ok(Some(serde_json::json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true
                })));
            };
            if hub_blocks_tool(&name) {
                let text = serde_json::json!({
                    "error": format!("이 hub 에서는 '{}' 도구 사용이 허용되지 않습니다.", name)
                })
                .to_string();
                return Ok(Some(serde_json::json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true
                })));
            }
            match gated_tool_call(state, &name, args, &handler, "stdio", &tool_scope_key("stdio")).await {
                Ok(result) => {
                    let text = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
                    Ok(Some(serde_json::json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    })))
                }
                Err(err) => {
                    let text = serde_json::json!({ "error": err }).to_string();
                    Ok(Some(serde_json::json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": true
                    })))
                }
            }
        }
        // Any notification, not only `initialized` — a notification gets no reply, error included.
        m if m.starts_with("notifications/") => Ok(None),
        other => Err((-32601, format!("method not found: {}", other))),
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    #[tokio::test]
    async fn a_notification_is_accepted_with_no_body() {
        let resp = notification_accepted();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty(), "202 carries no body: {body:?}");
        // stdio answers no notification either — `cancelled` used to come back as "method not found".
        let state = Arc::new(McpServerState::new(Arc::new(NoVault)));
        for m in ["notifications/initialized", "notifications/cancelled", "notifications/roots/list_changed"] {
            assert!(matches!(dispatch_method(&state, m, &Value::Null).await, Ok(None)), "{m}");
        }
        assert!(dispatch_method(&state, "nope/unknown", &Value::Null).await.is_err());
    }

    fn fa_like_config() -> Value {
        serde_json::json!({
            "name": "fa",
            "description": "financial analysis",
            "cacheInputs": ["statements"],
            "actionCatalog": {"actions": [{"id": "ratios", "params": {"statements": "DART rows"}}]},
            "input": {"properties": {
                "action": {"type": "string", "enum": ["ratios"]},
                "statements": {"type": ["array", "null"], "items": {"type": "object"}}
            }}
        })
    }

    /// The MCP surface must hand over the SAME step-three form the FC registry does, once the
    /// ladder has been walked. It did not until 2026-08-13: `typed_parameters` had one consumer
    /// (`ai.rs`), so a CLI turn saw the thin schema no matter how many schemas it had fetched —
    /// exactly the two-transport drift [[feedback_dual_tool_registry]] exists to catch.
    #[tokio::test]
    async fn the_mcp_list_publishes_the_same_typed_form_the_fc_path_does() {
        let config = fa_like_config();
        let surface = sysmod_surface::build_surface("fa", &config);
        let tool = McpTool {
            name: "sysmod_fa".to_string(),
            description: surface.description.clone(),
            input_schema: surface.thin_parameters.clone(),
            handler: Arc::new(NoopHandler),
        };
        let state = Arc::new(McpServerState::new(Arc::new(NoVault)));
        state
            .forms
            .write()
            .await
            .insert("sysmod_fa".to_string(), ("fa".to_string(), surface.form.clone()));

        // Before discovery: thin, so the gate keeps its teeth.
        let scope = tool_scope_key("test-token-parity");
        let before = schema_for_scope(&state, &tool, &scope).await;
        assert!(before.get("properties").is_none(), "thin until the ladder is walked: {before}");

        // After get_action_schema in this scope: the filled form, cache vocabulary included.
        conversation_scope::record_schema(&scope, "fa", "ratios");
        let after = schema_for_scope(&state, &tool, &scope).await;
        let props = after["properties"].as_object().expect("typed form");
        assert!(props.contains_key("statements"));
        assert!(
            props.contains_key("statementsCacheKey"),
            "the CLI surface must name the key the server accepts: {after}"
        );
        // …and the FC path derives byte-for-byte the same thing from the same material.
        let fc = sysmod_surface::parameters_for(&surface.form, &["ratios".to_string()]).unwrap();
        assert_eq!(after, fc, "the two transports must publish one form");
    }

    /// Publication and dispatch are different layers, and this is the line between them.
    ///
    /// The 35 per-module tools leave `tools/list` — their size was the smaller half; the real cost
    /// was that a module in the list can be called without discovering anything. They stay
    /// registered, because `tools/call` never asks this question and stored plans, cron pipelines
    /// and cached client lists all name them.
    #[test]
    fn the_per_module_tools_leave_the_list_and_the_rung_takes_their_place() {
        let state = Arc::new(McpServerState::new(Arc::new(NoVault)));
        assert!(!is_tool_visible(&state, "sysmod_kiwoom"));
        assert!(!is_tool_visible(&state, "sysmod_korea_invest_trade"));
        assert!(is_tool_visible(&state, sysmod_surface::MODULE_EXEC_TOOL));
        assert!(is_tool_visible(&state, "render"), "non-module tools are untouched");
    }

    /// The gates ask the handler which module a call targets. On the rung that answer comes from
    /// the call — and if it ever stopped doing so, `requiresApproval` would find no declaration
    /// and a live order would dispatch without a card.
    #[test]
    fn the_rung_reports_the_module_the_call_names() {
        let handler = SysmodToolHandler {
            module_name: None,
            module_manager: bare_module_manager(),
        };
        let args = serde_json::json!({"module": "upbit-trade", "action": "place_order"});
        assert_eq!(handler.target_module(&args), Some("upbit-trade".to_string()));
        // No module named = nothing to gate on, and the call is refused rather than guessed at.
        assert_eq!(handler.target_module(&serde_json::json!({"action": "x"})), None);
        assert_eq!(handler.target_module(&serde_json::json!({"module": "  "})), None);

        // A per-module registration still answers with its own, whatever the args say.
        let pinned = SysmodToolHandler {
            module_name: Some("kiwoom".to_string()),
            module_manager: bare_module_manager(),
        };
        assert_eq!(pinned.target_module(&args), Some("kiwoom".to_string()));
    }

    /// A ModuleManager over the real adapters pointed at a temp dir — the handler needs one to
    /// exist, and these tests never reach it. Hand-written port stubs would be six more copies of
    /// a trait that changes.
    fn bare_module_manager() -> Arc<ModuleManager> {
        let dir = std::env::temp_dir();
        Arc::new(ModuleManager::new(
            Arc::new(crate::adapters::sandbox::ProcessSandboxAdapter::new(dir.clone())),
            Arc::new(crate::adapters::storage::LocalStorageAdapter::new(&dir)),
            Arc::new(NoVault),
        ))
    }

    struct NoopHandler;
    #[async_trait::async_trait]
    impl McpToolHandler for NoopHandler {
        async fn call(&self, _args: Value) -> Result<Value, String> {
            Ok(Value::Null)
        }
    }

    struct NoVault;
    impl firebat_core::ports::IVaultPort for NoVault {
        fn get_secret(&self, _key: &str) -> Option<String> {
            None
        }
        fn set_secret(&self, _key: &str, _value: &str) -> bool {
            true
        }
        fn delete_secret(&self, _key: &str) -> bool {
            true
        }
        fn list_keys(&self) -> Vec<String> {
            Vec::new()
        }
        fn list_keys_by_prefix(&self, _prefix: &str) -> Vec<String> {
            Vec::new()
        }
    }
}

/// The three doors a module can open to the outside without the admin key — `mcpAccess`,
/// `upload` / `_uploadSlots`, `publicStatus` — over the real storage adapter in a temp workspace.
/// Everything up to the media store and the module run is exercised; those two need a store and
/// a sandboxed process and are left to the live test.
#[cfg(test)]
mod module_door_tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    struct MemVault(StdMutex<HashMap<String, String>>);
    impl IVaultPort for MemVault {
        fn get_secret(&self, key: &str) -> Option<String> {
            self.0.lock().unwrap().get(key).cloned()
        }
        fn set_secret(&self, key: &str, value: &str) -> bool {
            self.0.lock().unwrap().insert(key.to_string(), value.to_string());
            true
        }
        fn delete_secret(&self, key: &str) -> bool {
            self.0.lock().unwrap().remove(key).is_some()
        }
        fn list_keys(&self) -> Vec<String> {
            self.0.lock().unwrap().keys().cloned().collect()
        }
        fn list_keys_by_prefix(&self, prefix: &str) -> Vec<String> {
            self.0.lock().unwrap().keys().filter(|k| k.starts_with(prefix)).cloned().collect()
        }
    }

    /// A workspace holding one user module `door` with the given config.
    fn workspace(tag: &str, config: Value) -> (std::path::PathBuf, Arc<ModuleManager>, Arc<MemVault>) {
        let dir = std::env::temp_dir().join(format!("fb-door-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("user/modules/door")).unwrap();
        std::fs::write(dir.join("user/modules/door/config.json"), config.to_string()).unwrap();
        let vault = Arc::new(MemVault(StdMutex::new(HashMap::new())));
        let mm = Arc::new(ModuleManager::new(
            Arc::new(crate::adapters::sandbox::ProcessSandboxAdapter::new(dir.clone())),
            Arc::new(crate::adapters::storage::LocalStorageAdapter::new(&dir)),
            vault.clone(),
        ));
        (dir, mm, vault)
    }

    fn sig_of(path: &str) -> String {
        path.rsplit("sig=").next().unwrap().to_string()
    }

    /// A screen action declared on its catalog row is refused on the shared executor rung — the
    /// row is the home, and the MCP gate read only the legacy top-level list.
    #[tokio::test]
    async fn row_declared_ui_only_is_refused_over_mcp() {
        let (dir, mm, _vault) = workspace(
            "uionly",
            serde_json::json!({
                "name": "door",
                "runtime": "python",
                "actionCatalog": { "actions": [
                    { "id": "landed", "name": "landed", "uiOnly": true },
                    { "id": "count", "name": "count" }
                ]},
                "input": { "type": "object", "properties": { "action": { "type": "string" } } }
            }),
        );
        let rung = SysmodToolHandler { module_name: None, module_manager: mm.clone() };
        let out = rung
            .call(serde_json::json!({ "module": "door", "action": "landed" }))
            .await
            .unwrap();
        assert_eq!(out["success"], false, "{out}");
        assert_eq!(out["uiOnly"], true, "{out}");
        // The legacy top-level list still closes the gate on its own.
        std::fs::write(
            dir.join("user/modules/door/config.json"),
            serde_json::json!({
                "name": "door",
                "runtime": "python",
                "uiOnly": ["count"],
                "input": { "type": "object", "properties": { "action": { "type": "string" } } }
            })
            .to_string(),
        )
        .unwrap();
        let rung = SysmodToolHandler { module_name: None, module_manager: mm };
        let out = rung
            .call(serde_json::json!({ "module": "door", "action": "count" }))
            .await
            .unwrap();
        assert_eq!(out["uiOnly"], true, "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn sha_hex(b: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(b))
    }

    #[tokio::test]
    async fn upload_refusals_say_which_rule() {
        let (dir, mm, _) = workspace(
            "refuse",
            serde_json::json!({"name": "door", "runtime": "python",
                "upload": {"action": "uploaded", "maxBytes": 16, "types": ["image/png"]}}),
        );
        let exp = now() + 600;
        let sig = sig_of(&mm.upload_path("door", "s1", exp));
        // The PNG signature and one chunk length — what the byte check reads.
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\r".to_vec();
        let status = |r: Result<Value, firebat_core::managers::module::UploadRefusal>| {
            r.err().map(|e| e.status).unwrap_or(200)
        };

        assert_eq!(status(mm.accept_upload("nodoor", "s1", exp, &sig, "image/png", None, png.clone()).await), 404);
        assert_eq!(status(mm.accept_upload("door", "s1", exp, "00", "image/png", None, png.clone()).await), 403);
        // A signature is bound to its slot and its expiry, not just the module.
        assert_eq!(status(mm.accept_upload("door", "s2", exp, &sig, "image/png", None, png.clone()).await), 403);
        assert_eq!(status(mm.accept_upload("door", "s1", exp + 1, &sig, "image/png", None, png.clone()).await), 403);
        assert_eq!(
            status(mm.accept_upload("door", "s1", exp, &sig, "image/png", Some(&"0".repeat(64)), png.clone()).await),
            400
        );
        let past = now() - 5;
        let past_sig = sig_of(&mm.upload_path("door", "s1", past));
        assert_eq!(status(mm.accept_upload("door", "s1", past, &past_sig, "image/png", None, png.clone()).await), 410);
        assert_eq!(status(mm.accept_upload("door", "s1", exp, &sig, "image/png", None, [png.clone(), b"01234".to_vec()].concat()).await), 413);
        // Bytes that are not the image their type claims.
        assert_eq!(status(mm.accept_upload("door", "s1", exp, &sig, "image/png", None, b"0123456789AB".to_vec()).await), 415);
        assert_eq!(status(mm.accept_upload("door", "s1", exp, &sig, "image/jpeg", None, png.clone()).await), 415);
        assert_eq!(status(mm.accept_upload("door", "s1", exp, &sig, "", None, png.clone()).await), 415);
        // Everything passes; no media store is wired in this workspace — and the address takes
        // the hash in either case and the type with parameters.
        assert_eq!(
            status(mm.accept_upload("door", "s1", exp, &sig.to_uppercase(), "Image/PNG; x=1", Some(&sha_hex(&png).to_uppercase()), png.clone()).await),
            503
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A slot whose file is made somewhere else holds its place in the media store at once — an
    /// address a chat card can watch — and the upload to that slot fills that place instead of
    /// adding another file.
    #[tokio::test]
    async fn a_held_place_turns_into_the_uploaded_file() {
        let cfg = serde_json::json!({"name": "door", "runtime": "python",
            "upload": {"action": "landed", "types": ["image/png", "image/webp"]}});
        let (dir, mm, _) = workspace("held", cfg.clone());
        let media = Arc::new(firebat_core::managers::media::MediaManager::new(Arc::new(
            crate::adapters::media::LocalMediaAdapter::new(&dir),
        )));
        mm.set_media_intake(Arc::new(firebat_core::managers::media::MediaIntake(media.clone())));
        let output = |data: Value| -> firebat_core::ports::ModuleOutput {
            serde_json::from_value(serde_json::json!({"success": true, "data": data})).unwrap()
        };

        let mut out = output(serde_json::json!({"id": "r1",
            "_mediaPending": [{"slot": "r1", "contentType": "image/webp", "waitSec": 600}]}));
        mm.hold_declared_places("door", Some(&cfg), &mut out).await;
        assert!(out.data.get("_mediaPending").is_none(), "{}", out.data);
        let place = out.data["media"].clone();
        let url = place["url"].as_str().unwrap().to_string();
        let slug = place["slug"].as_str().unwrap().to_string();
        assert!(url.starts_with("/user/media/") && url.ends_with(".webp"), "{url}");
        assert_eq!(out.data["pendingMedia"][0]["slot"], "r1");
        assert_eq!(out.data["pendingMedia"][0]["url"], place["url"]);
        let rec = media.stat(&slug).await.unwrap().unwrap();
        assert_eq!(rec.status.as_deref(), Some("rendering"));
        assert!(rec.wait_until.unwrap() > now() * 1000);

        // The same slot again: the same place.
        let mut again =
            output(serde_json::json!({"_mediaPending": {"slot": "r1", "contentType": "image/webp"}}));
        mm.hold_declared_places("door", Some(&cfg), &mut again).await;
        assert_eq!(again.data["media"], place);

        // The upload fills it. A png where a webp was guessed keeps the slug; the extension
        // follows the bytes.
        let exp = now() + 600;
        let sig = sig_of(&mm.upload_path("door", "r1", exp));
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        let refusal = mm
            .accept_upload("door", "r1", exp, &sig, "image/png", None, png.clone())
            .await
            .unwrap_err();
        // `door` has no main.py, so its declared action cannot run — the file is stored all the same.
        assert_eq!(refusal.status, 502, "{refusal:?}");
        let rec = media.stat(&slug).await.unwrap().unwrap();
        assert_eq!(rec.status.as_deref(), Some("done"));
        assert_eq!(rec.ext, "png");
        assert!(rec.wait_until.is_none());
        assert!(dir.join(format!("user/media/{slug}.png")).exists());
        // A failure reported after the file arrived changes nothing.
        let mut late = output(serde_json::json!({"_mediaFailed": [{"slot": "r1", "error": "late"}]}));
        mm.hold_declared_places("door", Some(&cfg), &mut late).await;
        assert_eq!(media.stat(&slug).await.unwrap().unwrap().status.as_deref(), Some("done"));

        // A place whose file is not coming is closed as failed.
        let mut out =
            output(serde_json::json!({"_mediaPending": [{"slot": "r2", "contentType": "image/png"}]}));
        mm.hold_declared_places("door", Some(&cfg), &mut out).await;
        let slug2 = out.data["media"]["slug"].as_str().unwrap().to_string();
        let mut gone = output(
            serde_json::json!({"_mediaFailed": [{"slot": "r2", "error": "generator busy"}]}),
        );
        mm.hold_declared_places("door", Some(&cfg), &mut gone).await;
        let rec = media.stat(&slug2).await.unwrap().unwrap();
        assert_eq!(rec.status.as_deref(), Some("error"));
        assert_eq!(rec.error_msg.as_deref(), Some("generator busy"));

        // A type the module does not take, and a module without `upload`, are said — not swallowed.
        let mut bad =
            output(serde_json::json!({"_mediaPending": [{"slot": "r3", "contentType": "video/mp4"}]}));
        mm.hold_declared_places("door", Some(&cfg), &mut bad).await;
        assert!(bad.data["pendingMediaError"].as_str().unwrap().contains("video/mp4"), "{}", bad.data);
        assert!(bad.data.get("media").is_none());
        let mut none =
            output(serde_json::json!({"_mediaPending": [{"slot": "r4", "contentType": "image/png"}]}));
        mm.hold_declared_places("door", Some(&serde_json::json!({"name": "door"})), &mut none).await;
        assert!(none.data["pendingMediaError"].as_str().unwrap().contains("upload"), "{}", none.data);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_same_file_again_gets_the_first_answer_and_another_file_a_conflict() {
        let (dir, mm, _) = workspace(
            "replay",
            serde_json::json!({"name": "door", "runtime": "python", "upload": {"action": "uploaded"}}),
        );
        let body = b"video bytes".to_vec();
        let first = serde_json::json!({"success": true, "media": {"url": "/user/media/x.mp4"}});
        std::fs::create_dir_all(dir.join("data/uploads/door")).unwrap();
        std::fs::write(
            dir.join("data/uploads/door/s1.json"),
            serde_json::json!({"sha256": sha_hex(&body), "done": true, "response": first}).to_string(),
        )
        .unwrap();
        // Expired by now — a retry of a finished upload still gets its answer.
        let exp = now() - 60;
        let sig = sig_of(&mm.upload_path("door", "s1", exp));
        let again = mm.accept_upload("door", "s1", exp, &sig, "video/mp4", None, body.clone()).await;
        assert_eq!(again.unwrap(), first);
        let other = mm.accept_upload("door", "s1", exp, &sig, "video/mp4", None, b"other".to_vec()).await;
        assert_eq!(other.unwrap_err().status, 409);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_module_key_opens_the_modules_that_declared_it() {
        let (dir, mm, vault) = workspace(
            "key",
            serde_json::json!({"name": "door", "runtime": "python", "mcpAccess": {"secret": "DOOR_KEY"}}),
        );
        let key = "0123456789abcdef0123456789abcdef";
        assert!(mm.mcp_key_modules(key).await.is_empty(), "no value issued yet → opens nothing");
        vault.set_secret("user:DOOR_KEY", key);
        assert_eq!(mm.mcp_key_modules(key).await, vec!["door".to_string()]);
        assert!(mm.mcp_key_modules("0123456789abcdef0123456789abcdee").await.is_empty());
        assert!(mm.mcp_key_modules("").await.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn public_status_needs_the_declaration() {
        let (dir, mm, _) =
            workspace("status", serde_json::json!({"name": "door", "runtime": "python"}));
        assert_eq!(mm.public_status("door").await.unwrap_err(), 404);
        assert_eq!(mm.public_status("../door").await.unwrap_err(), 404);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same key on a new connection is the same caller, and it is not the caller an ordinary
    /// token of the same text would be.
    #[test]
    fn a_module_key_call_lands_on_the_key_scope() {
        assert_eq!(call_scope("k-1", true), conversation_scope::module_key_scope("k-1"));
        assert_eq!(call_scope("k-1", false), tool_scope_key("k-1"));
        assert_ne!(call_scope("k-1", true), call_scope("k-1", false));
    }

    #[test]
    fn a_module_key_reaches_its_modules_through_two_tools_only() {
        let mods = vec!["muse".to_string(), "hotdeal".to_string()];
        let args = |m: &str| serde_json::json!({"module": m, "action": "list"});
        assert!(module_key_refusal("run_module_action", &args("muse"), &mods).is_none());
        assert!(module_key_refusal("get_action_schema", &args("hotdeal"), &mods).is_none());
        assert!(module_key_refusal("run_module_action", &args("upbit-trade"), &mods).is_some());
        assert!(module_key_refusal("run_module_action", &serde_json::json!({}), &mods).is_some());
        assert!(module_key_refusal("save_page", &args("muse"), &mods).is_some());
        assert!(module_key_refusal("sysmod_muse", &args("muse"), &mods).is_some());
    }

    #[test]
    fn upload_addresses_become_whole_on_the_host_the_caller_reached() {
        let mut h = HeaderMap::new();
        assert_eq!(request_origin(&h), None);
        h.insert("x-forwarded-host", "firebat.co.kr".parse().unwrap());
        assert_eq!(request_origin(&h).as_deref(), Some("https://firebat.co.kr"));
        h.insert("x-forwarded-proto", "http".parse().unwrap());
        assert_eq!(request_origin(&h).as_deref(), Some("http://firebat.co.kr"));
        h.insert("x-forwarded-host", "evil.com/path".parse().unwrap());
        assert_eq!(request_origin(&h), None);

        let mut v = serde_json::json!({"success": true, "data": {
            "uploadUrls": {"r1": "/api/upload/muse/r1?exp=1&sig=ab", "r2": "https://x/y"},
            "note": "/api/upload/muse/r1"
        }});
        absolutize_upload_urls(&mut v, "https://firebat.co.kr");
        assert_eq!(v["data"]["uploadUrls"]["r1"], "https://firebat.co.kr/api/upload/muse/r1?exp=1&sig=ab");
        assert_eq!(v["data"]["uploadUrls"]["r2"], "https://x/y");
        assert_eq!(v["data"]["note"], "/api/upload/muse/r1");
    }
}
