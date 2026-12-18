//! 정적 도구 등록 — 옛 TS AiManager.registerStaticToolsToManager Rust port (Phase B-17a).
//!
//! 매니저 reference 받아 ToolManager 에 핸들러 closure 등록. AiManager 가 dispatch 호출 시
//! 매니저 메서드 호출 → 결과 JSON 으로 반환. LLM stub 위에서도 도구 호출 e2e 검증 가능.
//!
//! Phase B-17+ 후속:
//! - 정적 도구 27 개 전체 (옛 TS register_static_tools 1:1)
//! - 동적 sysmod_* / mcp_* / render_* 등록 — buildToolDefinitions (60초 캐시)
//! - 도구 schema 메타데이터 (description / input_schema) 등록 — LLM 도구 전달용

use std::sync::Arc;

use crate::managers::consolidation::ConsolidationManager;
use crate::managers::conversation::ConversationManager;
use crate::managers::entity::EntityManager;
use crate::managers::episodic::EpisodicManager;
use crate::managers::event::EventManager;
use crate::managers::library::LibraryManager;
use crate::managers::memory_file::{MemoryEntry, MemoryFileManager};
use crate::managers::skill_file::{SkillEntry, SkillFileManager};
use crate::managers::template::{apply_placeholders, TemplateConfig, TemplateManager};
use crate::managers::mcp::McpManager;
use crate::managers::media::MediaManager;
use crate::managers::module::ModuleManager;
use crate::managers::page::PageManager;
use crate::managers::schedule::ScheduleManager;
use crate::managers::secret::SecretManager;
use crate::managers::task::{PipelineStep, TaskManager};
use crate::managers::tool::{make_handler, ToolDefinition, ToolManager};
use crate::ports::{
    CronScheduleOptions, EntitySearchOpts, EventSearchOpts, FactSearchOpts, INetworkPort,
    IStoragePort, IStructuredExtractPort, ITtsPort, IVaultPort, ListRecentOpts, NetworkRequest,
    SandboxExecuteOpts, SaveEntityInput, SaveEventInput, SaveFactInput, TimelineOpts,
};
use crate::utils::sysmod_cache::SysmodCacheAdapter;
use crate::utils::timezone::resolve_user_tz;
use chrono::{TimeZone, Utc};

pub struct CoreToolHandlers {
    pub page: Arc<PageManager>,
    pub schedule: Arc<ScheduleManager>,
    pub media: Arc<MediaManager>,
    pub conversation: Arc<ConversationManager>,
    pub storage: Arc<dyn IStoragePort>,
    pub entity: Arc<EntityManager>,
    pub episodic: Arc<EpisodicManager>,
    pub consolidation: Arc<ConsolidationManager>,
    pub module: Arc<ModuleManager>,
    pub mcp: Arc<McpManager>,
    /// SSE 알림 — save_page / delete_page / save_module 등 사이드바 갱신 자동 발행
    /// (옛 TS core/index.ts:734+ notifySidebar 패턴 1:1).
    pub event: Arc<EventManager>,
    /// 큰 sysmod 응답 (yfinance / 한투 / 키움 / DART 등 50행+ 시계열) 의 `_cache` envelope
    /// 자동 저장 + AI 가 cache_read / cache_grep / cache_aggregate / cache_drop 도구로 조회.
    /// sandbox 가 envelope 변환 후 cacheKey 만 AI 에게 전달 — main context 토큰 절약.
    pub cache: Arc<SysmodCacheAdapter>,
    /// 파이프라인 즉시 실행 (run_task). task=파이프라인 도메인 (cron=스케줄과 구분).
    pub task: Arc<TaskManager>,
    /// 자료 라이브러리 하이브리드 검색 (search_library).
    pub library: Arc<LibraryManager>,
    /// 라이브러리 문서 → 구조화 JSON (library_extract_structured, Upstage IE). 시험지·논문 등
    /// 업로드 자료를 스키마 대비 구조화(문항↔보기 귀속 구조적) — parse 의 reading-order 한계 우회.
    pub extract: Arc<dyn IStructuredExtractPort>,
    /// 시크릿 조회 (request_secret) — 옛 MCP 전용이라 FC 모델이 못 쓰던 것 대칭화.
    pub secret: Arc<SecretManager>,
    /// HTTP 요청 (network_request) — 옛 MCP 전용 대칭화.
    pub network: Arc<dyn INetworkPort>,
    /// 페이지 템플릿 CRUD (list/get/save_template). get_template 시 placeholder 치환.
    pub template: Arc<TemplateManager>,
    /// 템플릿 placeholder 치환의 날짜/시간 tz resolve 용.
    pub vault: Arc<dyn IVaultPort>,
    /// 운영 메모리 (data/memory 파일) — memory_save / memory_read / memory_list / memory_delete.
    /// owner-scoped (hub_context 활성 시 AiManager 가 owner 주입).
    pub memory_file: Arc<MemoryFileManager>,
    /// 스킬 (case 매뉴얼, */skills 파일) — list/get/save/delete/search_skill. 인덱스 상시주입 +
    /// 본문 온디맨드. owner-scoped (hub_context 활성 시 owner 주입). system∪user 병합.
    pub skill_file: Arc<SkillFileManager>,
    /// TTS 합성 (tts 도구) — LC 오디오 생성. provider/voice 는 어댑터가 설정·키에서 해석.
    pub tts: Arc<dyn ITtsPort>,
}

/// 정적 도구 N개 등록. ToolManager.register (메타) + register_handler (closure).
/// AiManager.process_with_tools 가 dispatch 호출 시 매니저 메서드 자동 호출.
pub fn register_core_tools(tools: &Arc<ToolManager>, h: CoreToolHandlers) {
    register_tool_schema_tool(tools);
    register_page_tools(tools, &h);
    register_storage_tools(tools, &h);
    register_schedule_tools(tools, &h);
    register_media_tools(tools, &h);
    register_conversation_tools(tools, &h);
    register_entity_tools(tools, &h);
    register_episodic_tools(tools, &h);
    register_consolidation_tools(tools, &h);
    register_memory_file_tools(tools, &h);
    register_skill_tools(tools, &h);
    register_module_tools(tools, &h);
    register_mcp_tools(tools, &h);
    register_cache_tools(tools, &h);
    register_task_library_tools(tools, &h);
    register_meta_render_tools(tools, &h);
    register_infra_parity_tools(tools, &h);
    register_template_tools(tools, &h);
    register_tts_tool(tools, &h);
    register_build_tools(tools);
}

/// TTS 도구 — 스크립트 + 화자 억양으로 LC 오디오 생성. provider/voice 는 설정·자동배정(AI 는 억양만).
/// 캐시: 같은 (provider+script+화자+style) = 같은 파일 재사용(switch-back 재생성 0). conv-scoped 저장(대화 삭제 시 cascade).
/// The timing a caller needs from a synthesis, from the alignment we already compute.
///
/// `tts` used to answer `{url, cached}` while holding word-level timings and writing them to a
/// sidecar file nobody but the listening component reads. Measured 2026-08-29 on a 60-second
/// explainer: to learn the length the model had to discover and call another module
/// (`motion duration`) — three rounds and one empty call — and, still knowing nothing about where
/// each sentence fell, it timed the visuals by hand against a single audio file. The picture drifts
/// from the voice for the rest of the video. A response that states what it already knows costs
/// nothing and removes both.
fn tts_timing(lines: &[crate::ports::TtsLine]) -> serde_json::Value {
    let seconds = lines.iter().map(|l| l.end).fold(0.0_f64, f64::max);
    serde_json::json!({
        "seconds": (seconds * 1000.0).round() / 1000.0,
        "lines": lines
            .iter()
            .map(|l| serde_json::json!({
                "text": l.text,
                "at": (l.start * 1000.0).round() / 1000.0,
                "end": (l.end * 1000.0).round() / 1000.0,
            }))
            .collect::<Vec<_>>(),
    })
}

fn register_tts_tool(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    tools.register(ToolDefinition {
        name: "tts".to_string(),
        description: "Text to listening audio; returns { url, seconds, lines:[{text, at, end}] } — `url` for a `listening` component's audioUrl, `seconds` for the length you have to fit, and `lines` for where each sentence actually lands (place a caption, a scene or a `voices` entry at that `at` and picture and voice cannot drift). You choose the script and, for dialogues, each speaker's accent and gender (realistic to the target test); provider comes from settings, and so does the voice unless you name one. Multi-speaker: write 'Name: line' per turn and list those names in `speakers`. A line of `[pause: N]` on its own inserts N seconds of silence (ours, not an audio tag). Cached — the same script and voice is not regenerated."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "script": {"type": "string", "description": "Spoken text. Multi-speaker dialogue = one 'Name: line' per line (names match speakers[].name). Inline tags in angle brackets, always in ENGLISH even when the script is not, act where they stand. Sounds and breaks: <laugh>, <sigh>, <gasp>, <breath>, <throat-clearing>, <whispers>, <short pause>, <long pause>. A way of speaking, in your own words — <excited>, <sarcastic>, <very fast> — holds for the words after it to the end of that line. A tag is the lever for a change that happens INSIDE the script; direction.performance is for how the whole take sounds."},
                "speakers": {
                    "type": "array",
                    "description": "Dialogue speakers (omit for single-voice monologue). Each = {name, performance?, gender?}.",
                    "items": {"type": "object", "properties": {
                        "name": {"type": "string", "description": "Speaker name as written in the script 'Name:' lines."},
                        "performance": {"type": "string", "description": "This speaker's own delivery (e.g. 'British accent', 'speaks quickly'). Added under the shared one."},
                        "gender": {"type": "string", "description": "'male' or 'female' — infer from the dialogue/role; picks a matching voice."}
                    }}
                },
                "direction": {"type": "object", "description": "How it is performed, in four named slots. It travels beside the script, so put every instruction here and only spoken words in `script`. Give only the slots you mean, a phrase or a sentence each: long persona text makes the voice drift.", "properties": {"profile": {"type": "string", "description": "Who this voice is — identity, archetype, age, background."}, "scene": {"type": "string", "description": "Where it happens and the vibe of the room."}, "performance": {"type": "string", "description": "How it is delivered: breathing, pace, articulation, accent."}, "context": {"type": "string", "description": "How the performer enters the scene — a starting point, not the script."}}},
                "retake": {"type": "boolean", "description": "Synthesize again even though this script was made before, and replace the stored take. The cache answers with the file it already has, so an unusable take — a line read too slowly, a Korean line that came back in English — is permanent for that script until you ask for a new one here. Use it when you are rejecting a take, not by default: a set of clips is only one set because unchanged lines keep their file."},
                "voice": {"type": "string", "description": "Name the single voice instead of taking the one in settings. Name it whenever a set of clips has to sound like one person: settings can change between two calls and the voice is otherwise not yours to hold. The name goes to the provider as given, and the provider answers if it has no such voice. Ignored when `speakers` is given."}
            },
            "required": ["script"]
        }),
        source: "core".to_string(),
    });
    let tts = h.tts.clone();
    let media = h.media.clone();
    tools.register_handler(
        "tts",
        make_handler(move |args| {
            let tts = tts.clone();
            let media = media.clone();
            async move {
                use std::hash::{Hash, Hasher};
                let script = args
                    .get("script")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "script")])
                    })?;
                let slot = |k: &str| -> Option<String> {
                    args.get("direction")
                        .and_then(|v| v.get(k))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                };
                let direction = crate::ports::TtsDirection {
                    profile: slot("profile"),
                    scene: slot("scene"),
                    performance: slot("performance"),
                    context: slot("context"),
                };
                let want_voice = args
                    .get("voice")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                // 「다시 뽑아라」 — 캐시가 대답하지 못하게 한다. 읽기만 건너뛰고 쓰기는 그대로라,
                // 새 테이크가 같은 이름에 덮여 다음 호출부터는 그것이 그 지문의 소리가 된다.
                let retake = args.get("retake").and_then(|v| v.as_bool()).unwrap_or(false);
                let speakers: Vec<crate::ports::TtsSpeaker> = args
                    .get("speakers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| {
                                let o = s.as_object()?;
                                let name = o
                                    .get("name")
                                    .or_else(|| o.get("speaker"))
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())?;
                                let st = o
                                    .get("performance")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty());
                                let voice = o
                                    .get("voice")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                let gender = o
                                    .get("gender")
                                    .or_else(|| o.get("sex"))
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty());
                                Some(crate::ports::TtsSpeaker { speaker: name, voice, performance: st, gender })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                // conv 스코프(저장 + 대화삭제 cascade). FC=ai.rs 가 convId 자동주입 / CLI(MCP)=AI 가
                // [Conversation id] 힌트로 convId 전달 / 둘 다 없으면 공유(_shared — 캐시는 동작,
                // cascade 만 skip = best-effort).
                let conv = args
                    .get("convId")
                    .or_else(|| args.get("currentConvId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("_shared")
                    .to_string();
                // effective provider → 캐시키·확장자. provider 바뀌면 키 달라져 새 파일(switch-back=캐시히트).
                let (provider, model) = tts.effective_config();
                // browser = 키 없음/브라우저 선택 → 서버 파일 생성 0. listening 컴포넌트가 클라 Web Speech 로 낭독.
                if provider == "browser" {
                    return Ok(serde_json::json!({ "browser": true }));
                }
                // 어느 보이스로 날지를 **합성 전에** 정한다 — 캐시키가 여기서 정해지기 때문이다.
                // 멀티스피커는 화자별로 따로 배정되니 단일 보이스가 안 쓰이고, 그 값을 키에 넣으면
                // 설정만 바꿔도 남의 대화 캐시가 통째로 무효가 된다.
                let voice = if speakers.is_empty() {
                    tts.effective_voice(&want_voice)
                } else {
                    String::new()
                };
                let ext = if provider == "openai" { "mp3" } else { "wav" };
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                provider.hash(&mut hasher);
                // The model is part of the voice: the same name in another model is another take on
                // the person. Without it a set of clips would keep its old files and gain new ones
                // in a different voice as soon as one line changed. Files already in use stay.
                model.hash(&mut hasher);
                script.hash(&mut hasher);
                for sp in &speakers {
                    sp.speaker.hash(&mut hasher);
                    sp.performance.hash(&mut hasher);
                    sp.gender.hash(&mut hasher);
                }
                // 네 칸이 다 열쇠에 들어간다 — 하나만 바뀌어도 다른 소리다.
                direction.profile.hash(&mut hasher);
                direction.scene.hash(&mut hasher);
                direction.performance.hash(&mut hasher);
                direction.context.hash(&mut hasher);
                // 보이스가 키에 없으면 「같은 지문 = 같은 소리」가 거짓이 된다 — 설정이 바뀐 뒤에도
                // 옛 파일이 적중으로 돌아오고, 그때 새로 생긴 줄만 새 화자가 된다. 그 통로가 오늘
                // 한 편 안에서 화자를 갈라 놓았다.
                // ⚠️ 이 줄이 단일 화자의 옛 열쇠를 전부 바꾼다 — 옛 파일은 그대로 살아 있으니
                // 이미 실린 영상·페이지는 무사하고, 같은 지문을 다시 부르면 그때 한 번 다시 난다.
                // 멀티스피커는 비어 있을 때 안 넣어 열쇠가 그대로다(쓰이지도 않는 값이다).
                if !voice.is_empty() {
                    voice.hash(&mut hasher);
                }
                let name = format!("tts-{:016x}.{ext}", hasher.finish());
                let hit = if retake { None } else { media.conv_attachment_url(&conv, &name).await? };
                if let Some(url) = hit {
                    // A cache hit answers the same shape or the caller learns the timing from a
                    // fresh call and not from a repeat — the alignment is already on disk beside
                    // the audio, so read it back rather than making the answer depend on luck.
                    let mut out = serde_json::json!({ "url": url, "cached": true });
                    if let Ok(Some((bytes, _))) = media
                        .read_conv_attachment(&conv, &format!("{name}.lrc.json"))
                        .await
                    {
                        if let Ok(lines) =
                            serde_json::from_slice::<Vec<crate::ports::TtsLine>>(&bytes)
                        {
                            if let (Some(o), Some(t)) =
                                (out.as_object_mut(), tts_timing(&lines).as_object())
                            {
                                for (k, v) in t {
                                    o.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                    return Ok(out);
                }
                let req = crate::ports::TtsRequest {
                    provider,
                    model,
                    text: script,
                    voice: voice.clone(),
                    speakers,
                    direction,
                    align: true, // listening 오디오 — LRC 정렬(노래방·단어 seek)
                    wav: false,
                };
                let result = tts.synthesize(&req).await?;
                let url = media.save_conv_attachment(&conv, &name, &result.audio).await?;
                // LRC sidecar — 단어별 타임스탬프(정독 노래방 fill·단어 클릭 seek). 컴포넌트가
                // audioUrl + ".lrc.json" 으로 유도해 fetch. best-effort(정렬 실패 시 줄 0 → 미저장).
                if !result.lines.is_empty() {
                    if let Ok(json) = serde_json::to_vec(&result.lines) {
                        let lrc_name = format!("{name}.lrc.json");
                        let _ = media.save_conv_attachment(&conv, &lrc_name, &json).await;
                    }
                }
                let mut out = serde_json::json!({ "url": url, "cached": false });
                if let (Some(o), Some(t)) = (out.as_object_mut(), tts_timing(&result.lines).as_object()) {
                    for (k, v) in t {
                        o.insert(k.clone(), v.clone());
                    }
                }
                Ok(out)
            }
        }),
    );
}

/// Operational memory tools (data/memory files): save / read / list (index) / delete.
/// This is the curated, always-relevant operational knowledge — distinct from Recall
/// (entity/fact semantic store). The index is injected into the system prompt every turn;
/// use memory_read to pull a full entry on demand. `owner` is injected by AiManager when a
/// hub context is active (visitor isolation); admin omits it.
fn register_memory_file_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // memory_save — create or update one operational-memory entry (overwrites same name).
    tools.register(ToolDefinition {
        name: "memory_save".to_string(),
        description: "A durable operational-memory entry — a reusable lesson, how-to or preference. Overwrites the same name. `description` = the one line shown in the index; `content` = the body. category user|feedback|project|reference is injected into your context every turn (what you should always follow); category 'idea' is a Firebat improvement you noticed while operating — it is NOT injected back, the operator reads it. Stable knowledge only; a fact about a subject goes to save_entity_fact."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "short slug, also the filename"},
                "category": {"type": "string", "enum": ["user", "feedback", "project", "reference", "idea"]},
                "description": {"type": "string", "description": "one-line summary for the index"},
                "content": {"type": "string", "description": "full body"}
            },
            "required": ["name", "content"]
        }),
        source: "core".to_string(),
    });
    let mf = h.memory_file.clone();
    tools.register_handler(
        "memory_save",
        make_handler(move |args| {
            let mf = mf.clone();
            async move {
                #[derive(serde::Deserialize)]
                struct SaveArgs {
                    name: String,
                    #[serde(default)]
                    category: String,
                    #[serde(default)]
                    description: String,
                    #[serde(default)]
                    content: String,
                    #[serde(default)]
                    owner: Option<String>,
                }
                let a: SaveArgs = serde_json::from_value(args)
                    .map_err(|e| format!("memory_save args: {e}"))?;
                let entry = MemoryEntry {
                    category: a.category,
                    name: a.name,
                    description: a.description,
                    content: a.content,
                    // In-turn memory_save = explicit request or MEMORY_WRITE_MODE-gated judgment
                    // (F1-scoped) — treated as promoted; only cron extraction stages at 0.5.
                    confidence: 1.0,
                };
                mf.save(a.owner.as_deref(), &entry).await?;
                Ok(serde_json::json!({"ok": true, "name": entry.name}))
            }
        }),
    );

    // memory_read — full entry by name.
    tools.register(ToolDefinition {
        name: "memory_read".to_string(),
        description: "Read one operational-memory entry by name (full body). \
            Names come from the index (the <OPERATIONAL_MEMORY> block or memory_list)."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "name": {"type": "string"} },
            "required": ["name"]
        }),
        source: "core".to_string(),
    });
    let mf = h.memory_file.clone();
    tools.register_handler(
        "memory_read",
        make_handler(move |args| {
            let mf = mf.clone();
            async move {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "memory_read: name required".to_string())?;
                let owner = args.get("owner").and_then(|v| v.as_str());
                let entry = mf.read(owner, name).await?;
                serde_json::to_value(entry).map_err(|e| e.to_string())
            }
        }),
    );

    // memory_list — the index (one line per entry, grouped by category).
    tools.register(ToolDefinition {
        name: "memory_list".to_string(),
        description: "List operational memory as an index (name + one-line description per entry, \
            grouped by category). Use memory_read for a full entry."
            .to_string(),
        parameters: serde_json::json!({ "type": "object", "properties": {} }),
        source: "core".to_string(),
    });
    let mf = h.memory_file.clone();
    tools.register_handler(
        "memory_list",
        make_handler(move |args| {
            let mf = mf.clone();
            async move {
                let owner = args.get("owner").and_then(|v| v.as_str());
                let index = mf.get_index(owner).await?;
                Ok(serde_json::json!({"index": index}))
            }
        }),
    );

    // memory_delete — remove one entry by name.
    tools.register(ToolDefinition {
        name: "memory_delete".to_string(),
        description: "Delete one operational-memory entry by name.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "name": {"type": "string"} },
            "required": ["name"]
        }),
        source: "core".to_string(),
    });
    let mf = h.memory_file.clone();
    tools.register_handler(
        "memory_delete",
        make_handler(move |args| {
            let mf = mf.clone();
            async move {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "memory_delete: name required".to_string())?;
                let owner = args.get("owner").and_then(|v| v.as_str());
                mf.delete(owner, name).await?;
                Ok(serde_json::json!({"ok": true}))
            }
        }),
    );

    // memory_grep — substring search over entry bodies (+ name/description).
    tools.register(ToolDefinition {
        name: "memory_grep".to_string(),
        description: "Search operational-memory bodies by substring (case-insensitive). \
            Returns matching entries with only the matching lines. Use when the index \
            (<OPERATIONAL_MEMORY>) hints an entry is relevant and you want the detail \
            without reading the whole file."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "query": {"type": "string"} },
            "required": ["query"]
        }),
        source: "core".to_string(),
    });
    let mf = h.memory_file.clone();
    tools.register_handler(
        "memory_grep",
        make_handler(move |args| {
            let mf = mf.clone();
            async move {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "memory_grep: query required".to_string())?;
                let owner = args.get("owner").and_then(|v| v.as_str());
                let hits = mf.grep(owner, query).await?;
                serde_json::to_value(hits).map_err(|e| e.to_string())
            }
        }),
    );
}

/// Skill tools (*/skills files): get / list (index) / save / delete / search. Skills are on-demand
/// case manuals (how to use tools/templates for a case). The index (<SKILLS_AVAILABLE>) is injected
/// every turn; get_skill pulls a full manual on demand. `owner` is injected by AiManager for hub.
fn register_skill_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // get_skill — full manual by slug. The main on-demand load (slug from the <SKILLS_AVAILABLE> index).
    tools.register(ToolDefinition {
        name: "get_skill".to_string(),
        description: "Load a skill's full manual by slug; slugs come from the <SKILLS_AVAILABLE> index. Before a task an available skill covers, load it and follow it — the index line is a trigger, not a summary. A large skill keeps its detail in reference documents that the manual lists; load one with `reference` rather than guessing what it holds."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "slug": {"type": "string"},
                "reference": {
                    "type": "string",
                    "description": "optional — load one reference document of this skill instead of the manual body. Names are listed at the end of the manual; call without it first."
                }
            },
            "required": ["slug"]
        }),
        source: "core".to_string(),
    });
    let sf = h.skill_file.clone();
    tools.register_handler(
        "get_skill",
        make_handler(move |args| {
            let sf = sf.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "get_skill: slug required".to_string())?;
                let owner = args.get("owner").and_then(|v| v.as_str());
                // reference 지정 = 그 스킬의 참조 문서 한 편만. 본문은 색인이고 상세는 여기 —
                // 큰 매뉴얼을 통째 로드하지 않기 위한 온디맨드 경로.
                if let Some(r) = args
                    .get("reference")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let body = sf.read_reference(owner, slug, r).await?;
                    return Ok(serde_json::json!({ "slug": slug, "reference": r, "body": body }));
                }
                let entry = sf.read(owner, slug).await?;
                serde_json::to_value(entry).map_err(|e| e.to_string())
            }
        }),
    );

    // list_skills — the index (slug + description per skill, grouped by kind).
    tools.register(ToolDefinition {
        name: "list_skills".to_string(),
        description: "List available skills as an index (slug + one-line description, grouped by \
            kind). Same content as the always-injected <SKILLS_AVAILABLE> block; use get_skill for a \
            full manual."
            .to_string(),
        parameters: serde_json::json!({ "type": "object", "properties": {} }),
        source: "core".to_string(),
    });
    let sf = h.skill_file.clone();
    tools.register_handler(
        "list_skills",
        make_handler(move |args| {
            let sf = sf.clone();
            async move {
                let owner = args.get("owner").and_then(|v| v.as_str());
                let index = sf.get_index(owner).await?;
                Ok(serde_json::json!({"index": index}))
            }
        }),
    );

    // save_skill — create or update one skill (overwrites same slug). Authoring.
    tools.register(ToolDefinition {
        name: "save_skill".to_string(),
        description: "Save a case manual, overwriting the same slug. kind = design | tool-usage | procedure | persona | policy. `description` = when to use it plus trigger words ONLY — never summarize HOW, because a recipe-flavoured index line makes models act from the index and skip the manual. `content` = the manual itself (which tools and templates, steps, output, pitfalls). Context-conditional guidance belongs here, not in always-on memory_save."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "slug": {"type": "string", "description": "short slug, also the filename"},
                "name": {"type": "string"},
                "kind": {"type": "string", "enum": ["design", "tool-usage", "procedure", "persona", "policy"]},
                "description": {"type": "string", "description": "one-line 'when to use' trigger"},
                "content": {"type": "string", "description": "the manual (markdown)"}
            },
            "required": ["slug", "content"]
        }),
        source: "core".to_string(),
    });
    let sf = h.skill_file.clone();
    tools.register_handler(
        "save_skill",
        make_handler(move |args| {
            let sf = sf.clone();
            async move {
                #[derive(serde::Deserialize)]
                struct SaveArgs {
                    slug: String,
                    #[serde(default)]
                    name: String,
                    #[serde(default)]
                    kind: String,
                    #[serde(default)]
                    description: String,
                    #[serde(default)]
                    content: String,
                    #[serde(default)]
                    owner: Option<String>,
                }
                let a: SaveArgs =
                    serde_json::from_value(args).map_err(|e| format!("save_skill args: {e}"))?;
                let name = if a.name.trim().is_empty() {
                    a.slug.clone()
                } else {
                    a.name
                };
                let entry = SkillEntry {
                    slug: a.slug,
                    name,
                    kind: a.kind,
                    description: a.description,
                    content: a.content,
                    source: "user".to_string(),
                    overrides_system: false,
                };
                sf.save(a.owner.as_deref(), &entry).await?;
                Ok(serde_json::json!({"ok": true, "slug": entry.slug}))
            }
        }),
    );

    // delete_skill — remove one skill by slug (writable owner dir; system skills are repo-managed).
    tools.register(ToolDefinition {
        name: "delete_skill".to_string(),
        description: "Delete one skill by slug (your own; shipped system skills are managed in the repo)."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "slug": {"type": "string"} },
            "required": ["slug"]
        }),
        source: "core".to_string(),
    });
    let sf = h.skill_file.clone();
    tools.register_handler(
        "delete_skill",
        make_handler(move |args| {
            let sf = sf.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "delete_skill: slug required".to_string())?;
                let owner = args.get("owner").and_then(|v| v.as_str());
                sf.delete(owner, slug).await?;
                Ok(serde_json::json!({"ok": true}))
            }
        }),
    );

    // search_skills is registered by AiManager::register_action_catalog_tools (semantic,
    // E5 catalog). Do NOT register a version here: register_core_tools runs AFTER the
    // AiManager builder in main.rs, so a registration here silently overwrites the semantic
    // one (2026-07-11: the old substring version shadowed it — natural-language queries
    // like "주가 전망" returned empty and the model concluded no skill existed).
}

/// 옛 MCP 전용이라 FC 모델(Gemini/Vertex)이 못 쓰던 도구를 ToolManager 에도 등록 — 양 경로 대칭.
/// execute(user 모듈) / run_cron_job(예약 잡 즉시 실행) / request_secret(시크릿 조회) /
/// network_request(HTTP). MCP 핸들러(ExecuteHandler/RunCronJobHandler/RequestSecretHandler/
/// NetworkRequestHandler)와 같은 매니저 메서드 위임 = 동작 일치.
fn register_infra_parity_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // execute — the path spelling of a user-module call. These strings used to send the model to
    // `sysmod_<name>`, which stopped being published when every module moved behind one executor:
    // the advice named a tool that is not in the list, on four surfaces at once. `execute` also
    // routes a `user/modules/<name>` path through the same rung as the executor now, so "not
    // reachable here" was only ever about which NAME to use.
    let module = h.module.clone();
    tools.register_tool(
        ToolDefinition {
            name: "execute".to_string(),
            description: "Run a user-defined module under user/modules by path. Every module — user or system — can also be run by name with run_module_action({module, action}), which is the usual way; this exists for the path form. Args: {path: 'user/modules/<name>', inputData: {…module input fields}}.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "user/modules/<name> path of a user-defined module. A system module is run by name: run_module_action({module, action})."},
                    "inputData": {"type": "object", "description": "The module's input fields."}
                },
                "required": ["path"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let module = module.clone();
            async move {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "execute: 'path' is required (user/modules/<name>). To call a module by name — system or user — use run_module_action({module, action}); find the action with search_module_actions first.".to_string())?
                    .to_string();
                // execute = user/modules only (system modules via sysmod_*). Confine like file tools.
                let path = crate::utils::hub_context::confine_hub_path(&args, &path)?;
                let input = args.get("inputData").cloned().unwrap_or(serde_json::json!({}));
                if input.is_object() && input.as_object().map(|m| m.is_empty()).unwrap_or(false) {
                    return Ok(serde_json::json!({"success": false, "error": "execute: 'inputData' must not be an empty object — fill the module's input fields. get_action_schema(module, action) lists them."}));
                }
                // Same rung as `run_module_action` when the path names a user module — see
                // `execute_module_path`. The two tools are two spellings of one call, not two
                // ways in, so a user module gets is_enabled, input validation, auto-cache and
                // its declared timeout exactly like a system one.
                match module
                    .execute_module_path(&path, &input, &SandboxExecuteOpts::default())
                    .await
                {
                    Ok(output) => Ok(if output.success {
                        crate::utils::module_envelope::success_envelope(output.data)
                    } else {
                        serde_json::json!({"success": false, "error": output.error.unwrap_or_default()})
                    }),
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );

    // run_cron_job — 예약된 jobId 즉시 1회 실행 (cron 도메인). run_task(파이프라인)와 구분.
    let schedule = h.schedule.clone();
    tools.register_tool(
        ToolDefinition {
            name: "run_cron_job".to_string(),
            description: "예약된 cron 잡을 jobId 로 즉시 1회 실행. (파이프라인 즉시 실행은 run_task.)".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "jobId": {"type": "string"} },
                "required": ["jobId"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let schedule = schedule.clone();
            async move {
                let job_id = args
                    .get("jobId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "run_cron_job: jobId 필수".to_string())?
                    .to_string();
                // 주입된 owner 로 스코프 (admin=None=무검사, hub=자기 잡만). 지금 hub 차단이라 미도달이나 latent 방어.
                let owner = args.get("owner").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                match schedule.trigger_now_owned(&job_id, owner).await {
                    Ok(()) => Ok(serde_json::json!({"success": true})),
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );

    // stream_watch_* — persistent realtime watches (config `ws.streams` declarative).
    let module_stream = h.module.clone();
    tools.register_tool(
        ToolDefinition {
            name: "stream_watch_start".to_string(),
            description: "Start a persistent realtime watch declared in a module's config `ws.streams`. Events go to the event bus under the returned topic; notify:'module:<name>' also hands each frame batch to that module. To show them live in chat, render live_feed (events) or live_chart (numeric tick, valueField dot-path) with that topic. Survives restarts until stream_watch_stop.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "module": {"type": "string", "description": "module name, exactly as the module index gives it"},
                    "stream": {"type": "string", "description": "stream key declared under the module's ws.streams"},
                    "args": {"type": "object", "description": "stream template params (e.g. {seq})"},
                    "notify": {"type": "string", "description": "Where frames go besides the event bus. 'module:<name>' runs that module on the frames (it must be enabled and declare the sink action). Omit or 'none' = event bus only."},
                    "notifyAction": {"type": "string", "description": "Action to call for a module: sink (default on_stream_event)."},
                    "notifyMinIntervalMs": {"type": "integer", "description": "Floor between two sink runs for this watch. Frames arriving inside the window are coalesced into the next run instead of starting a process each — set this for tick streams (e.g. 3000)."},
                    "notifyJob": {"type": "string", "description": "A scheduled job to run the instant a batch of frames has been handled, instead of waiting for its next scheduled time. Use it when an event has to reach something the sink cannot do itself — placing an order, for instance: the sink can run a module but cannot use what the module returns, so the work belongs in a pipeline that is already registered. Fires after the module sink, so the job reads what it just recorded, and runs under the cron context like any scheduled fire."},
                    "label": {"type": "string", "description": "human-readable label used in notifications"},
                    "mock": {"type": "boolean"}
                },
                "required": ["module", "stream"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let module = module_stream.clone();
            async move {
                let m = args
                    .get("module")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "stream_watch_start: module required".to_string())?
                    .to_string();
                let stream = args
                    .get("stream")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "stream_watch_start: stream required".to_string())?
                    .to_string();
                let wargs = args.get("args").cloned().unwrap_or(serde_json::json!({}));
                let notify = args
                    .get("notify")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty() && *s != "none")
                    .map(String::from);
                let notify_action = args
                    .get("notifyAction")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let notify_min_interval_ms = args
                    .get("notifyMinIntervalMs")
                    .and_then(|v| v.as_u64());
                let notify_job = args
                    .get("notifyJob")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let label = args.get("label").and_then(|v| v.as_str()).map(String::from);
                let mock = args.get("mock").and_then(|v| v.as_bool()).unwrap_or(false);
                match module
                    .start_stream(
                        &m,
                        &stream,
                        &wargs,
                        crate::managers::module::StreamNotify {
                            to: notify,
                            action: notify_action,
                            min_interval_ms: notify_min_interval_ms,
                            job: notify_job,
                        },
                        label,
                        mock,
                    )
                    .await
                {
                    Ok(v) => Ok(serde_json::json!({"success": true, "watch": v})),
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );

    let module_stream = h.module.clone();
    tools.register_tool(
        ToolDefinition {
            name: "stream_watch_stop".to_string(),
            description: "Stop a realtime watch by watchId (sends the declared unsubscribe frame best-effort).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "watchId": {"type": "string"} },
                "required": ["watchId"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let module = module_stream.clone();
            async move {
                let id = args
                    .get("watchId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "stream_watch_stop: watchId required".to_string())?
                    .to_string();
                match module.stop_stream(&id).await {
                    Ok(removed) => Ok(serde_json::json!({"success": true, "removed": removed})),
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );

    let module_stream = h.module.clone();
    let page_for_watches = h.page.clone();
    let schedule_for_watches = h.schedule.clone();
    tools.register_tool(
        ToolDefinition {
            name: "stream_watch_list".to_string(),
            description: "List active realtime watches with live status (state/lastEvent/eventCount) AND who consumes each one: the published pages whose spec carries its topic, and whether its notifyJob is a job that actually exists.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
            source: "core".to_string(),
        },
        move |_args| {
            let module = module_stream.clone();
            let page = page_for_watches.clone();
            let schedule = schedule_for_watches.clone();
            async move {
                // A watch row used to say how it was doing and never who needed it, so deciding
                // whether one was abandoned meant guessing from its label. It is a bad guess:
                // acting on it stopped a watch two published pages were reading, and nothing
                // anywhere said they were (2026-08-10). The answer is derivable — a page bakes the
                // topic into its spec, and a notifyJob either names a registered job or does not —
                // so the list states it instead of leaving it to be inferred.
                let mut watches = module.list_streams();
                let slugs: Vec<String> = page.list().into_iter().map(|p| p.slug).collect();
                let specs: Vec<(String, String)> = slugs
                    .into_iter()
                    .filter_map(|slug| {
                        page.get(&slug)
                            .map(|rec| (slug, serde_json::to_string(&rec.spec).unwrap_or_default()))
                    })
                    .collect();
                let jobs: Vec<String> = schedule.list().into_iter().map(|j| j.job_id).collect();
                for w in watches.iter_mut() {
                    let Some(obj) = w.as_object_mut() else { continue };
                    let topic = obj.get("topic").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !topic.is_empty() {
                        let used: Vec<&str> = specs
                            .iter()
                            .filter(|(_, spec)| spec.contains(&topic))
                            .map(|(slug, _)| slug.as_str())
                            .collect();
                        obj.insert("usedByPages".to_string(), serde_json::json!(used));
                    }
                    if let Some(job) = obj.get("notifyJob").and_then(|v| v.as_str()).map(String::from) {
                        if !job.is_empty() {
                            obj.insert(
                                "notifyJobRegistered".to_string(),
                                serde_json::json!(jobs.iter().any(|j| *j == job)),
                            );
                        }
                    }
                }
                Ok(serde_json::json!({"success": true, "watches": watches}))
            }
        },
    );

    // request_secret — 시크릿 등록 여부만 (present). 값은 절대 AI 에 반환 안 함(인젝션 유출 방지 — 모듈은 sandbox env 로 받음). AI 는 키 저장 불가 — 사용자만 등록.
    let secret = h.secret.clone();
    tools.register_tool(
        ToolDefinition {
            name: "request_secret".to_string(),
            description: "시크릿 등록 여부 조회 (present). 값 자체는 반환하지 않음. AI 는 키 저장 불가 — 사용자가 설정에서 직접 등록.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "name": {"type": "string"} },
                "required": ["name"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let secret = secret.clone();
            async move {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "request_secret: name 필수".to_string())?
                    .to_string();
                let present = !secret.get_user(&name).unwrap_or_default().is_empty();
                Ok(serde_json::json!({"success": true, "name": name, "present": present}))
            }
        },
    );

    // network_request — 가벼운 HTTP 요청.
    let network = h.network.clone();
    let net_cache = h.cache.clone();
    tools.register_tool(
        ToolDefinition {
            name: "network_request".to_string(),
            description: "HTTP 요청. {url, method?, headers?, body?, timeoutMs?}.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "method": {"type": "string"},
                    "headers": {"type": "object"},
                    "body": {},
                    "timeoutMs": {"type": "integer"}
                },
                "required": ["url"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let network = network.clone();
            let cache = net_cache.clone();
            async move {
                let url = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "network_request: url 필수".to_string())?
                    .to_string();
                // SSRF guard — block internal/private/metadata targets (prompt-injection defense).
                if let Some(reason) = crate::utils::net_guard::is_blocked_fetch_url(&url) {
                    tracing::warn!(target: "network", url = %url, %reason, "[network_request] SSRF blocked");
                    return Ok(serde_json::json!({"success": false, "error": format!("network_request blocked ({reason}) — internal/private addresses are not allowed")}));
                }
                let method = args
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or("GET")
                    .to_string();
                let headers: Option<std::collections::HashMap<String, String>> = args
                    .get("headers")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let body = args.get("body").cloned();
                let timeout_ms = args.get("timeoutMs").and_then(|v| v.as_i64()).unwrap_or(30_000) as u64;
                // MCP NetworkRequestHandler 와 동일 진단 로깅 (관찰성 대칭).
                tracing::info!(target: "network", url = %url, method = %method, timeout_ms = timeout_ms, "[network_request] start");
                let req = NetworkRequest { url: url.clone(), method, headers, body, timeout_ms };
                match network.fetch(req).await {
                    Ok(resp) => {
                        tracing::info!(target: "network", url = %url, status = resp.status, ok = resp.ok, "[network_request] response received");
                        // A fetched page is a document like any module's — it goes through the
                        // same choke point, so the model gets a preview plus a key it can grep
                        // and page. Without this the whole body rode inline and the transport
                        // clipped it: a 172 KB page reached the model as its `<head>` and the
                        // answer said the page held nothing (measured 2026-08-15).
                        let data = crate::utils::auto_cache::apply_auto_cache(
                            serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null),
                            &cache,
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
        },
    );
}

/// task(파이프라인 즉시 실행) + library(자료 하이브리드 검색) 도구.
/// 옛엔 MCP 에만 있어 FC 모델(Gemini/Vertex)이 못 불렀다 (drift). MCP RunTaskHandler /
/// SearchLibraryHandler 와 같은 매니저 메서드 위임 → 동작 일치.
fn register_task_library_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // run_task — 파이프라인 즉시 실행. task=파이프라인 / cron=스케줄(schedule_task) 구분.
    let task = h.task.clone();
    tools.register_tool(
        ToolDefinition {
            name: "run_task".to_string(),
            description: "파이프라인 즉시 실행 (예약 아님). pipeline = step 배열. 예약·반복은 schedule_task 사용.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "pipeline": {
                    "type": "array",
                    "description": "Pipeline steps. The step grammar is NOT published here — call get_tool_schema(\"run_task\") for it and write the steps from that, never from memory."
                } },
                "required": ["pipeline"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let task = task.clone();
            async move {
                let pipeline = args
                    .get("pipeline")
                    .cloned()
                    .unwrap_or(serde_json::Value::Array(vec![]));
                let steps: Vec<PipelineStep> =
                    serde_json::from_value(pipeline).map_err(|e| format!("pipeline: {e}"))?;
                let result = task.execute_pipeline(&steps).await;
                Ok(if result.success {
                    serde_json::json!({"success": true, "data": result.data})
                } else {
                    serde_json::json!({"success": false, "error": result.error.unwrap_or_default()})
                })
            }
        },
    );

    // search_library — 하이브리드 RAG (dense E5 + sparse BM25 + RRF). MCP SearchLibraryHandler 1:1.
    let library = h.library.clone();
    tools.register_tool(
        ToolDefinition {
            name: "search_library".to_string(),
            description: "자료 라이브러리 하이브리드 검색 (dense + sparse). 질문이 업로드 자료와 관련될 가능성이 있으면 명시 지시 없이 호출하라. query 필수. referenceIds 로 특정 자료 그룹만 (빈 배열/미지정 = 전체). limit 기본 5.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "owner": { "type": "string" },
                    "referenceIds": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let library = library.clone();
            async move {
                let owner = args
                    .get("owner")
                    .and_then(|v| v.as_str())
                    .unwrap_or("admin")
                    .to_string();
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "search_library: query 필수".to_string())?
                    .to_string();
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(5)
                    .clamp(1, 20);
                let reference_ids: Vec<String> = args
                    .get("referenceIds")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                match library.search_scoped(&owner, &reference_ids, &query, limit).await {
                    Ok(hits) if hits.is_empty() => Ok(serde_json::json!({
                        "success": true,
                        "data": [],
                        "hint": "매치된 자료가 없습니다. 동의어·핵심 명사·상위어 등 다른 키워드로 재검색하거나, referenceIds 를 비워 전체 자료를 검색해 보세요."
                    })),
                    Ok(hits) => Ok(serde_json::json!({"success": true, "data": hits})),
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );

    // library_extract_structured — 라이브러리 문서를 스키마 대비 구조화 JSON 으로 (Upstage IE).
    // search_library(RAG 검색)와 다른 축: 이건 시험지·논문·계약서를 통째로 구조화(문항·조항 등)
    // → quiz/table 등으로 렌더. schema 미지정 = 문서에서 자동 생성. reading-order 무관(의미 추출).
    let library_x = h.library.clone();
    let extract = h.extract.clone();
    tools.register_tool(
        ToolDefinition {
            name: "library_extract_structured".to_string(),
            description: "라이브러리 업로드 문서를 구조화 JSON 으로 추출 (Upstage 정보추출). 시험지→문항/보기, 계약서→조항, 표 문서 등 '구조가 있는 문서'를 스키마대로 뽑을 때. RAG 의미검색은 search_library, 이건 문서 통째 구조화(렌더용). sourceId 필수(search_library 결과·list 의 소스 id). schema = JSON schema object 또는 {name,schema} (미지정 = 문서에서 자동 생성). 반환 = 스키마 매칭 JSON.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "sourceId": { "type": "string", "description": "라이브러리 소스 id (업로드 문서)" },
                    "schema": {
                        "type": "object",
                        "description": "추출 JSON schema (미지정 = 문서에서 자동 생성). 예: {type:'object', properties:{questions:{type:'array', items:{...}}}}"
                    },
                    "owner": { "type": "string" }
                },
                "required": ["sourceId"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let library = library_x.clone();
            let extract = extract.clone();
            async move {
                let owner = args.get("owner").and_then(|v| v.as_str()).unwrap_or("admin").to_string();
                let source_id = args
                    .get("sourceId")
                    .or_else(|| args.get("source_id"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "library_extract_structured: sourceId 필수".to_string())?
                    .to_string();
                // schema = object 그대로 문자열화(어댑터가 정규화), 미지정 = None(자동 생성).
                let schema_json: Option<String> = args
                    .get("schema")
                    .filter(|v| !v.is_null())
                    .map(|v| v.to_string());
                let source = library
                    .get_source(&source_id)
                    .await
                    .map_err(|e| format!("소스 조회 실패: {e}"))?
                    .ok_or_else(|| format!("소스를 찾을 수 없습니다: {source_id}"))?;
                // owner-scope — 그 소스의 reference 를 이 owner 가 소유하는지 확인(cross-tenant 차단).
                let owned = library
                    .is_reference_owned(&source.reference_id, &owner)
                    .await
                    .unwrap_or(false);
                if !owned {
                    return Err("이 문서에 접근 권한이 없습니다.".to_string());
                }
                let Some(file_path) = source.file_path.filter(|p| !p.is_empty()) else {
                    return Err("원본 파일이 서버에 없습니다 (재업로드 필요).".to_string());
                };
                match extract.extract_structured(&file_path, schema_json.as_deref()).await {
                    Ok(json_str) => {
                        // 모델이 바로 렌더에 쓰도록 파싱된 JSON 을 data 로(문자열이면 그대로).
                        let data: serde_json::Value = serde_json::from_str(&json_str)
                            .unwrap_or(serde_json::Value::String(json_str));
                        Ok(serde_json::json!({"success": true, "data": data}))
                    }
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );
}

/// 템플릿 도구 — list/get/save. get_template 은 placeholder 치환(apply_placeholders) 적용.
/// owner: 인자 없거나 "admin" = admin scope(None), 그 외 = hub_id. chat·cron 양쪽 AI 사용.
fn register_template_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // list_templates — 사용 가능한 템플릿 목록(메타). 반복 형식 페이지 만들 때 먼저 확인.
    let template = h.template.clone();
    tools.register_tool(
        ToolDefinition {
            name: "list_templates".to_string(),
            description: "사용 가능한 페이지 템플릿 목록(slug·name·description·tags). 반복 형식의 페이지(일일 리포트 등)를 만들 땐 먼저 호출해 맞는 틀이 있는지 확인하라.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "owner": { "type": "string" } }
            }),
            source: "core".to_string(),
        },
        move |args| {
            let template = template.clone();
            async move {
                let owner = template_owner_opt(&args);
                let entries = template.list(owner.as_deref()).await;
                Ok(serde_json::json!({"success": true, "data": entries}))
            }
        },
    );

    // get_template — 1건 조회 + placeholder({date}/{time} 등) 현재 값 치환 +
    // 텍스트 shortcode({alias k="v"} — pageBinding 등록 alias 만) → module 블록 컴파일.
    let template = h.template.clone();
    let vault = h.vault.clone();
    let modules_for_template = h.module.clone();
    tools.register_tool(
        ToolDefinition {
            name: "get_template".to_string(),
            description: "템플릿 1건 조회 — spec(head+body)의 {date}/{time}/{datetime}/{year}/{month}/{day} 가 현재 값으로 치환되고, text 안의 {alias ...} shortcode(pageBinding 을 선언한 모듈의 alias — 예: {stock symbol=\"005930.KS\"})는 module 블록으로 컴파일돼 반환된다. 이 spec.body 를 save_page 의 body 골격으로 쓰거나, 채팅에서 정해진 형식으로 답할 때는 그대로 firebat-render fence 로 렌더해라(발행 없이 답변 모양만 그 템플릿). 동적 내용만 채운다. {slug}.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "slug": { "type": "string" }, "owner": { "type": "string" } },
                "required": ["slug"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let template = template.clone();
            let vault = vault.clone();
            let modules = modules_for_template.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "get_template: slug 필수".to_string())?
                    .to_string();
                let owner = template_owner_opt(&args);
                match template.get(owner.as_deref(), &slug).await {
                    Some(mut config) => {
                        let tz = resolve_user_tz(&vault);
                        let now = tz.from_utc_datetime(&Utc::now().naive_utc());
                        apply_placeholders(&mut config, now);
                        // shortcode → module 블록 컴파일 — 등록 alias(pageBinding) 만, 미등록 = 리터럴.
                        let mut config_json = serde_json::to_value(&config)
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(body) = config_json
                            .pointer_mut("/spec/body")
                            .and_then(|b| b.as_array_mut())
                        {
                            let aliases =
                                crate::utils::page_binding::collect_aliases(&modules).await;
                            let mut body_vec = std::mem::take(body);
                            crate::utils::page_binding::compile_shortcodes(&mut body_vec, &aliases);
                            *body = body_vec;
                        }
                        Ok(serde_json::json!({"success": true, "data": config_json}))
                    }
                    None => Ok(serde_json::json!({
                        "success": false,
                        "error": format!("템플릿 '{slug}' 을(를) 찾을 수 없습니다.")
                    })),
                }
            }
        },
    );

    // save_template — 생성/수정(upsert). config = {name, description?, tags?, spec:{head, body}}.
    let template = h.template.clone();
    tools.register_tool(
        ToolDefinition {
            name: "save_template".to_string(),
            description: "페이지 템플릿 생성/수정. {slug, config:{name, description, tags, spec:{head, body}}}. spec.body 는 컴포넌트 배열(save_page 와 동일 형식). 날짜처럼 매번 바뀌는 값은 {date}/{time} placeholder 로 두면 발행 시 치환됨.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "slug": { "type": "string" },
                    "config": serde_json::json!({
                        "type": "object",
                        "description": "Template config — {name, description?, tags?, spec}. `spec` is the same PageSpec skeleton save_page takes; {date}/{time} placeholders in it are substituted at publish time.",
                        "required": ["name", "spec"],
                        "additionalProperties": true,
                        "properties": {
                            "name": {"type": "string"},
                            "description": {"type": "string"},
                            "tags": {"type": "array", "items": {"type": "string"}},
                            "spec": crate::managers::page::PageManager::page_spec_schema()
                        }
                    }),
                    "owner": { "type": "string" }
                },
                "required": ["slug", "config"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let template = template.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "save_template: slug 필수".to_string())?
                    .to_string();
                let owner = template_owner_opt(&args);
                let config_val = args
                    .get("config")
                    .cloned()
                    .ok_or_else(|| "save_template: config 필수".to_string())?;
                let config: TemplateConfig = serde_json::from_value(config_val)
                    .map_err(|e| format!("save_template: config 형식 오류 — {e}"))?;
                match template.save(owner.as_deref(), &slug, &config).await {
                    Ok(()) => Ok(serde_json::json!({"success": true, "data": {"slug": slug}})),
                    Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
                }
            }
        },
    );
}

/// owner 결정 — 템플릿은 **per-instance scope**(hub 방문자끼리 공유, route.ts 와 동일).
/// hub: ai.rs 가 주입한 hubOwner(`<inst>:<sid>`)에서 instance id 만 추출. admin: None.
/// (per-visitor 가 아니라 instance 단위 — owner=`hub:<scope>` 접두형은 무시)
fn template_owner_opt(args: &serde_json::Value) -> Option<String> {
    if let Some(ho) = args
        .get("hubOwner")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(ho.to_string()); // 전체 세션 스코프(`<inst>:<sid>`) — 옛 split(':').next() 는 instance 만 추출 → 같은 위젯 세션끼리 템플릿 공유 버그
    }
    args.get("owner")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && *s != "admin" && !s.starts_with("hub:"))
        .map(String::from)
}

/// Project Builder tools — start_build / advance_build / cancel_build. Call the build_session engine
/// directly (no manager dependency). For building apps/pages via the standard steps
/// (requirements→design→refine→implement); the engine enforces the order via the advance gate.
/// Independent of plan mode — app builds go through PB regardless of on/off (the prompt triggers it).
/// What already MAKES this, asked of the action catalog — the ladder the model skipped.
///
/// 실측 (2026-08-19, 전문 판독): "아로하 노래방 만들어줘" opened a build card twice. The model
/// never searched: the resident skills index matched `page-and-build` ("페이지 만들어줘, 앱·게임
/// 제작") and its manual says builds go through the staged flow, while `sing` — which renders the
/// backing track AND the synced lyrics — is only reachable BEHIND a search. The resident surface
/// spoke and the module could not. So the entrance into the build asks on the model's behalf and
/// hands the answer back; the same query returned sing/render 0.540 with the unrelated runner-up
/// at 0.402, and the subject word ("아로하") is dropped by the catalog itself.
///
/// This REPORTS, never refuses: "build me a karaoke page that plays the track" is a real build,
/// and it wants exactly this module as its data source. The accident is a build card raised for a
/// deliverable a module already produces in one call.
async fn existing_capabilities(tools: &Arc<ToolManager>, request: &str) -> Option<serde_json::Value> {
    if request.trim().is_empty() || !tools.has_handler("search_module_actions") {
        return None;
    }
    let found = tools
        .dispatch(
            "search_module_actions",
            &serde_json::json!({ "query": request, "limit": 4 }),
        )
        .await
        .ok()?;
    let rows: Vec<serde_json::Value> = found
        .get("actions")?
        .as_array()?
        .iter()
        .filter(|r| r.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0) >= 0.45)
        .map(|r| {
            serde_json::json!({
                "module": r.get("module"),
                "action": r.get("action"),
                "name": r.get("name"),
            })
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    Some(serde_json::json!({ "existingCapabilities": rows }))
}

fn register_build_tools(tools: &Arc<ToolManager>) {
    use crate::utils::build_session::{self, BuildMode, BuildStep, BuildTier};

    let catalog = Arc::downgrade(tools);
    tools.register_tool(
        ToolDefinition {
            name: "start_build".to_string(),
            description: "Start a multi-step build of an app or page (requirements → design → refine → implement) — returns a session and the requirements instruction. Use it for any multi-step build regardless of plan mode; a simple one-off page needs only save_page. A build is a durable SCREEN the user operates: when an existing module already produces what was asked for (a track, a document, an image, a data file), this REFUSES and hands you those actions — call one, or come back with confirmedScreen=true once the user has said they want a screen. To MODIFY a published page, pass targetSlug — the flow becomes change-scope → apply and the existing spec is edited rather than rebuilt.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "request": { "type": "string", "description": "the user's build request" },
                    "targetSlug": { "type": "string", "description": "pass ONLY when MODIFYING an existing published page/app — its page slug. Switches the flow to modify mode (change-scope → apply, 2 steps). Omit for a new build." },
                    "confirmedScreen": { "type": "boolean", "description": "true only after the USER has said they want a durable screen to operate rather than the file itself. It overrides the refusal that fires when an existing module already produces what was asked for — never set it to get past that refusal on your own." },
                    "convId": { "type": "string", "description": "current conversation id (from the [Build tracking] hint). On the CLI path it is NOT auto-injected, so pass it — it keys the build to THIS conversation for cross-turn continuation, so concurrent builds in other conversations/devices never mix up." }
                },
                "required": ["request"]
            }),
            source: "core".to_string(),
        },
        move |args| {
            let catalog = catalog.clone();
            async move {
            let request = args.get("request").and_then(|v| v.as_str()).unwrap_or("");
            // scope key — prefer hub (hubOwner=inst:sid, visitor isolation), else convId.
            // Injected by ai.rs (FC dispatch) · inject_hub_owner (MCP) — not set by the AI directly (not in the schema).
            let scope = args.get("hubOwner").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
                .or_else(|| args.get("convId").and_then(|v| v.as_str()));
            // targetSlug 존재 = 수정 빌드 (변경점→적용 2단계, 기존 spec 로드). 검증은 M1 의
            // get_page 가 담당(엔진은 페이지 매니저 무의존 유지 — 없는 slug = AI 가 안내 후 cancel).
            let target = args
                .get("targetSlug")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mode = if target.is_some() { BuildMode::Modify } else { BuildMode::Create };
            // A new build whose product a module already makes does not open a session. Reporting
            // was not enough: with the hint in hand the model still opened the card and said so
            // out loud ("기존 노래·가사 기능을 연결하는 T2 앱으로", 실측 8/19 turn 73). So the
            // default flips — the cheap, reversible path runs unless the USER asked for a screen.
            // A modify build is exempt: targetSlug already names the page it edits.
            let confirmed = args
                .get("confirmedScreen")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if mode == BuildMode::Create && !confirmed {
                if let Some(tm) = catalog.upgrade() {
                    if let Some(hint) = existing_capabilities(&tm, request).await {
                        let mut refusal = serde_json::json!({
                            "success": false,
                            "error": "이 요청이 만드는 것은 이미 있는 모듈의 산출물입니다 — 빌드                                       세션을 열지 않았습니다. 아래 액션 중 하나를 부르면 한 번에                                       끝납니다(get_action_schema → run_module_action). 사용자가                                       파일이 아니라 '조작하는 화면'을 원한다고 말했다면, 그때                                       start_build 를 confirmedScreen=true 로 다시 부르세요.",
                        });
                        if let (Some(r), Some(h)) = (refusal.as_object_mut(), hint.as_object()) {
                            for (k, v) in h {
                                r.insert(k.clone(), v.clone());
                            }
                        }
                        return Ok(refusal);
                    }
                }
            }
            let id = build_session::create_session(scope, request, mode, target);
            let data = serde_json::json!({
                "sessionId": id,
                "mode": if mode == BuildMode::Modify { "modify" } else { "create" },
                "targetSlug": target,
                "step": BuildStep::Requirements.key(),
                "stepPrompt": build_session::step_prompt(BuildStep::Requirements, None, mode)
            });
            Ok(serde_json::json!({ "success": true, "data": data }))
            }
        },
    );

    tools.register_tool(
        ToolDefinition {
            name: "advance_build".to_string(),
            description: "Save the current build step's output + advance to the next step. {sessionId, output, tier?(S1), auto?}. Returns the next step's instruction. The engine advances only one step per turn — present the step's options via suggest and call this AFTER the user responds (calling before the user selects is rejected). auto=true (user picked 'just do it all') runs to the end without further pauses.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "convId": { "type": "string", "description": "current conversation id (optional, from the [Build tracking] hint) — accepted for consistency; sessionId already identifies the build." },
                    "output": { "description": "the current step's output (summary/design/result, etc.)" },
                    "tier": { "type": "string", "enum": ["T1", "T2", "T3"], "description": "complexity classified in S1 (requirements)" },
                    "auto": { "type": "boolean", "description": "true when the user picks 'just do it all' — runs to the end with no further pauses" }
                },
                "required": ["sessionId", "output"]
            }),
            source: "core".to_string(),
        },
        move |args| async move {
            let session_id = args
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "advance_build: sessionId required".to_string())?
                .to_string();
            let output = args.get("output").cloned().unwrap_or(serde_json::Value::Null);
            if let Some(t) = args.get("tier").and_then(|v| v.as_str()) {
                let tier = match t {
                    "T1" => Some(BuildTier::T1),
                    "T2" => Some(BuildTier::T2),
                    "T3" => Some(BuildTier::T3),
                    _ => None,
                };
                if let Some(tier) = tier {
                    build_session::set_tier(&session_id, tier);
                }
            }
            if args.get("auto").and_then(|v| v.as_bool()) == Some(true) {
                build_session::set_auto_advance(&session_id, true); // user picked 'just do it all' → bypass the gate (one-shot).
            }
            build_session::set_step_output(&session_id, output);
            match build_session::advance_step(&session_id) {
                Ok(next) => {
                    let sess = build_session::get_session(&session_id);
                    let tier = sess.as_ref().and_then(|s| s.tier);
                    let mode = sess.as_ref().map(|s| s.mode).unwrap_or_default();
                    Ok(serde_json::json!({
                        "success": true,
                        "data": {
                            "sessionId": session_id,
                            "step": next.key(),
                            "done": next == BuildStep::Done,
                            "stepPrompt": build_session::step_prompt(next, tier, mode)
                        }
                    }))
                }
                Err(e) => Ok(serde_json::json!({"success": false, "error": e})),
            }
        },
    );

    tools.register_tool(
        ToolDefinition {
            name: "cancel_build".to_string(),
            description: "Cancel (abandon) an in-progress build session. Call when the user wants to stop the build or switch to another task. {sessionId}.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string" },
                    "convId": { "type": "string", "description": "current conversation id (optional, from the [Build tracking] hint) — accepted for consistency; sessionId already identifies the build." }
                },
                "required": ["sessionId"]
            }),
            source: "core".to_string(),
        },
        move |args| async move {
            let session_id = args
                .get("sessionId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "cancel_build: sessionId required".to_string())?;
            build_session::finish_session(session_id, false);
            Ok(serde_json::json!({ "success": true, "data": { "sessionId": session_id, "status": "abandoned" } }))
        },
    );
}

/// 메타 도구 — render / suggest / propose_plan. ToolManager(FC 모델) 노출용.
/// 옛엔 MCP 에만 있어 Gemini/Vertex 가 시각화·플랜카드·제안칩을 전혀 못 불렀다 (drift).
/// 실행 본체는 core 공유 소스(render_exec / plan_store) — MCP 핸들러와 동작 일치.
/// 결과(blocks / component=PlanCard / suggestions)는 AiManager 멀티턴 루프가 자동 변환.
fn register_meta_render_tools(tools: &Arc<ToolManager>, _h: &CoreToolHandlers) {
    use crate::managers::ai::render_exec;

    // render 도구 schema enum = 런타임 tool_mode 허용 타입(code/math/diagram)과 **동일 소스**.
    // 옛 버그: enum 이 component_names()(42개 전체)라 스키마↔런타임 드리프트 — 모델이 스키마 믿고
    // table/chart 를 도구로 보냄 → tool_mode 거부 → fence 안내 왕복. enum 을 3종으로 좁혀 애초에 못 고르게.
    // (그 외 컴포넌트는 reply 텍스트 firebat-render fence 로 — 한국어 인자 깨짐 방지.)
    let names: Vec<serde_json::Value> = render_exec::TOOL_ALLOWED_TYPES
        .iter()
        .map(|n| serde_json::Value::String((*n).to_string()))
        .collect();
    tools.register_tool(
        ToolDefinition {
            name: "render".to_string(),
            description: "코드/마크업 계열 컴포넌트(code / math / diagram) 전용 렌더링 도구. blocks 배열, 각 block = `type` + `props`. **그 외 모든 컴포넌트(table / callout / text / chart / quiz / … )는 이 도구로 만들지 말고 reply 텍스트에 ```firebat-render``` fence 로 직접 쓰세요** — 도구 인자에 넣으면 한국어 철자가 깨집니다. 도구가 code/math/diagram 외 type 을 받으면 거부합니다.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "blocks": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": { "type": "string", "enum": names },
                                "props": crate::managers::ai::component_registry::merged_props_schema(render_exec::TOOL_ALLOWED_TYPES)
                            },
                            "required": ["type", "props"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["blocks"],
                "additionalProperties": false
            }),
            source: "core".to_string(),
        },
        // tool_mode=true: reject components other than code/math/diagram (force fence, block Korean corruption).
        |args| async move { render_exec::render_blocks(&args, true, None) },
    );

    // suggest — 다음 행동 제안 칩 (AiManager 가 응답 suggestions 로 변환).
    tools.register_tool(
        ToolDefinition {
            name: "suggest".to_string(),
            description: "Next-action chips. Item forms: a plain string = standalone shortcut, sends IMMEDIATELY on click and cannot combine with other groups · {type:'toggle', label, options[] (required, non-empty), defaults?, single?} = a group submitted with the card's other groups under ONE Send button (multi-select; single:true = one-pick that STILL coexists with other groups) · {type:'input', label, placeholder?} = free text, same submit. Choose the form by whether the choices can coexist, never by habit. Applies to every suggest, build steps included.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "suggestions": { "type": "array", "items": { "type": "string" } } },
                "required": ["suggestions"]
            }),
            source: "core".to_string(),
        },
        |args| async move {
            Ok(serde_json::json!({
                "success": true,
                "suggestions": args.get("suggestions").cloned().unwrap_or(serde_json::Value::Array(vec![]))
            }))
        },
    );

    // propose_plan — plan 카드 제시 + ✓실행/⚙수정. 실행 본체 = plan_store 공유 소스.
    tools.register_tool(
        ToolDefinition {
            name: "propose_plan".to_string(),
            description: "복합·파괴적 작업 전 plan 카드 제시 (사용자 ✓실행 승인 후 실행). title + steps[] (각 {title, description?, tool?, args?}) + estimatedTime? + risks?. args = 이번 턴에 get_action_schema(+필요 시 이름→코드 lookup)로 검증을 마친 정확한 호출 인자 — tool+args 를 채운 스텝은 승인 시 시스템이 재발견 없이 기계적으로 실행한다. 이전 스텝 출력에 의존하거나 아직 검증 못 한 스텝은 args 를 생략(산문 스텝 = 실행 턴이 수행).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "steps": {
                        "type": "array",
                        "items": {
                            // A bare string is a step with that title — the parser accepts it,
                            // so the schema says so too (the schema is what a model believes).
                            "anyOf": [
                                { "type": "string" },
                                {
                                    "type": "object",
                                    "properties": {
                                        "title": { "type": "string" },
                                        "description": { "type": "string" },
                                        // The identifier rule lives here rather than in the plan-mode
                                        // prompt: it only applies while these steps are being
                                        // written, and it is this field it applies to.
                                        "tool": { "type": "string", "description": "The tool this step calls. Name an action id, stream key or param ONLY if it appeared in THIS turn's tool results — an invented identifier sends the execution turn hunting for something that does not exist. Not discovered yet? Write the step as the discovery itself." },
                                        "args": { "type": "object", "description": "verified call arguments (from this turn's get_action_schema / lookups) — filled = mechanically replayed on approval, so the approved turn spends no discovery budget. Omit when the step depends on an earlier step's output." }
                                    },
                                    "required": ["title"]
                                }
                            ]
                        }
                    },
                    "estimatedTime": { "type": "string" },
                    "risks": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["title", "steps"]
            }),
            source: "core".to_string(),
        },
        |args| async move { Ok(crate::utils::plan_store::build_propose_plan_result(&args)) },
    );
}

fn register_cache_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // cache_read — pagination 으로 records 가져오기
    tools.register(ToolDefinition {
        name: "cache_read".to_string(),
        description: "Read the records behind a sysmod `_cacheKey`, one PAGE at a time. It returns 50 rows unless you ask for more, and the response says `total`, `hasMore` and the exact next call — a series is not fully read until `hasMore` is false. For a whole series pass a `limit` that covers `total`; to answer a question about it without carrying it, use cache_grep (filter) or cache_aggregate (summarise) instead of paging through.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "cacheKey": {"type": "string", "description": "sysmod 응답의 `_cacheKey` 값"},
                "offset": {"type": "integer", "description": "Row to start at (default 0) — the previous response's `nextOffset`."},
                "limit": {"type": "integer", "description": "Rows to return (default 50). Pass one that covers `total` to read a series in one call."}
            },
            "required": ["cacheKey"]
        }),
        source: "core".to_string(),
    });
    let cache = h.cache.clone();
    tools.register_handler(
        "cache_read",
        make_handler(move |args| {
            let cache = cache.clone();
            async move {
                let key = args
                    .get("cacheKey")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_read: cacheKey 필수".to_string())?
                    .to_string();
                let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
                cache.read(&key, offset, limit)
            }
        }),
    );

    // cache_grep — 조건 필터 (9 op)
    tools.register(ToolDefinition {
        name: "cache_grep".to_string(),
        description: "Filter rows inside a cached sysmod result (`_cacheKey`) instead of re-fetching. field = dot notation, op = eq/ne/gt/gte/lt/lte/contains/in. An ISO date or timestamp string ('2026-07-31', '2026-07-31 09:00') compares chronologically, so filter a period here rather than paging offsets to find its edges. Rendering the full data = dataCacheKey in the fence; aggregates = cache_aggregate.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "cacheKey": {"type": "string"},
                "field": {"type": "string", "description": "field path, dot notation"},
                "op": {"type": "string", "enum": ["eq", "ne", "gt", "gte", "lt", "lte", "contains", "in"]},
                "value": {"description": "comparison value; type follows op"}
            },
            "required": ["cacheKey", "field", "op", "value"]
        }),
        source: "core".to_string(),
    });
    let cache = h.cache.clone();
    tools.register_handler(
        "cache_grep",
        make_handler(move |args| {
            let cache = cache.clone();
            async move {
                let key = args
                    .get("cacheKey")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_grep: cacheKey 필수".to_string())?
                    .to_string();
                let field = args
                    .get("field")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_grep: field 필수".to_string())?
                    .to_string();
                let op = args
                    .get("op")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_grep: op 필수".to_string())?
                    .to_string();
                let value = args
                    .get("value")
                    .cloned()
                    .ok_or_else(|| "cache_grep: value 필수".to_string())?;
                cache.grep(&key, &field, &op, &value)
            }
        }),
    );

    // cache_aggregate — 집계 (count/sum/avg/min/max)
    tools.register(ToolDefinition {
        name: "cache_aggregate".to_string(),
        description: "sysmod `_cacheKey` records 집계. op=count/sum/avg/min/max. field=숫자 필드 경로 (count 는 무시).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "cacheKey": {"type": "string"},
                "field": {"type": "string", "description": "숫자 필드 경로 (점 표기)"},
                "op": {"type": "string", "enum": ["count", "sum", "avg", "min", "max"]}
            },
            "required": ["cacheKey", "field", "op"]
        }),
        source: "core".to_string(),
    });
    let cache = h.cache.clone();
    tools.register_handler(
        "cache_aggregate",
        make_handler(move |args| {
            let cache = cache.clone();
            async move {
                let key = args
                    .get("cacheKey")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_aggregate: cacheKey 필수".to_string())?
                    .to_string();
                let field = args
                    .get("field")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let op = args
                    .get("op")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_aggregate: op 필수".to_string())?
                    .to_string();
                cache.aggregate(&key, &field, &op)
            }
        }),
    );

    // cache_drop — 단일 key 삭제
    tools.register(ToolDefinition {
        name: "cache_drop".to_string(),
        description: "sysmod `_cacheKey` 삭제 (재발급 강제 또는 LRU 정리).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "cacheKey": {"type": "string"}
            },
            "required": ["cacheKey"]
        }),
        source: "core".to_string(),
    });
    let cache = h.cache.clone();
    tools.register_handler(
        "cache_drop",
        make_handler(move |args| {
            let cache = cache.clone();
            async move {
                let key = args
                    .get("cacheKey")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "cache_drop: cacheKey 필수".to_string())?
                    .to_string();
                cache.drop_key(&key)?;
                Ok(serde_json::json!({"dropped": key}))
            }
        }),
    );
}

fn register_page_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    tools.register(ToolDefinition {
        name: "list_pages".to_string(),
        description: "공개 + 비공개 페이지 목록 조회. 인자 없음.".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        source: "core".to_string(),
    });
    let page = h.page.clone();
    tools.register_handler(
        "list_pages",
        make_handler(move |args| {
            let page = page.clone();
            async move {
                // project (hub: injected) → hub visitor sees only their own pages. admin = full list.
                Ok(serde_json::to_value(page.list_scoped(args.get("project").and_then(|v| v.as_str())))
                    .unwrap_or_default())
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "get_page".to_string(),
        description: "특정 slug 페이지 spec 조회.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"slug": {"type": "string"}},
            "required": ["slug"]
        }),
        source: "core".to_string(),
    });
    let page = h.page.clone();
    tools.register_handler(
        "get_page",
        make_handler(move |args| {
            let page = page.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "slug")]))?
                    .to_string();
                match page.get_scoped(&slug, args.get("project").and_then(|v| v.as_str())) {
                    Some(record) => Ok(serde_json::to_value(record).unwrap_or_default()),
                    None => Ok(serde_json::Value::Null),
                }
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "delete_page".to_string(),
        description: "특정 slug 페이지 삭제.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"slug": {"type": "string"}},
            "required": ["slug"]
        }),
        source: "core".to_string(),
    });
    let page = h.page.clone();
    let event_for_delete_page = h.event.clone();
    tools.register_handler(
        "delete_page",
        make_handler(move |args| {
            let page = page.clone();
            let event = event_for_delete_page.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "slug")]))?
                    .to_string();
                // project (hub: injected by ai.rs hub owner injection) scopes the delete — hub visitor
                // can only delete their own page. admin (no project) = unscoped. Cross-tenant guard.
                page.delete(&slug, args.get("project").and_then(|v| v.as_str()))?;
                // AI 미개입 자동 hook — 사이드바 SSE 갱신 (옛 TS notifySidebar 패턴).
                event.notify_sidebar();
                Ok(serde_json::json!({"deleted": slug}))
            }
        }),
    );

    // save_page — PageSpec JSON 저장 (publish / draft / private). AdSense 글 발행 핵심.
    // (옛 page_publish 자동 event hook 제거 2026-06-14 — 매 발행 = 사건 노이즈, 페이지 자체가 기록.
    //  사이드바 SSE 갱신 hook 만 유지. Recall events = 의미 있는 happening 만, 루틴 운영 제외.)
    tools.register(ToolDefinition {
        name: "save_page".to_string(),
        description: "Save a PageSpec. `slug` + `spec` required; status / project / visibility / password optional. **An existing slug is overwritten in place** — this tool has no collision suffix, so a job that publishes on a schedule must put the period in the slug to keep the earlier pages. A `module` block in spec.body ({type:\"module\", props:{module, args?, when:\"publish\"|\"request\"}}) is run at save time — only for modules declaring `pageBinding` — and its result blocks land in `_baked`; that block plus a cron `targetPath` of 'rebake:<slug>' is how a page refreshes itself. A `dataCacheKey` prop is baked to real data at save time too (one snapshot, never refreshed — use a module block for a page that must stay current).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "slug": {"type": "string"},
                "spec": crate::managers::page::PageManager::page_spec_schema(),
                "status": {"type": "string", "enum": ["published", "draft"]},
                "project": {"type": "string"},
                "visibility": {"type": "string", "enum": ["public", "password", "private"]},
                "password": {"type": "string"}
            },
            "required": ["slug", "spec"]
        }),
        source: "core".to_string(),
    });
    let page = h.page.clone();
    let event_for_save_page = h.event.clone();
    let modules_for_save_page = h.module.clone();
    let cache_for_save_page = h.cache.clone();
    tools.register_handler(
        "save_page",
        make_handler(move |args| {
            let page = page.clone();
            let event = event_for_save_page.clone();
            let modules = modules_for_save_page.clone();
            let cache = cache_for_save_page.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "slug")]))?
                    .to_string();
                let spec = args
                    .get("spec")
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "spec")]))?;
                let project = args.get("project").and_then(|v| v.as_str());
                // module 블록 publish-bake — 게이트(pageBinding opt-in·requiresApproval 거부·
                // hub skip·캡)는 헬퍼 단일 소스. 실패 = 해당 블록만 skip(저장은 계속).
                let mut spec = spec.clone();
                crate::utils::page_binding::bake_spec(&mut spec, &modules, project, Some(&cache)).await;
                let spec_str = serde_json::to_string(&spec).map_err(|e| {
                    crate::i18n::t(
                        "core.error.page.spec_serialize_failed",
                        None,
                        &[("detail", &e.to_string())],
                    )
                })?;
                let status = args
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("published");
                let visibility = args.get("visibility").and_then(|v| v.as_str());
                let password = args.get("password").and_then(|v| v.as_str());
                let landed = page.save(&slug, &spec_str, status, project, visibility, password)?;

                // AI 미개입 자동 hook: 사이드바 SSE 갱신 (옛 TS core/index.ts:858 notifySidebar).
                event.notify_sidebar();
                // Say which project it landed in. The value used to be dropped on the way in with
                // nothing in the answer to show it — the page saved fine and simply never joined a
                // group, so the loss was only visible days later in a listing.
                Ok(serde_json::json!({
                    "slug": slug,
                    "saved": true,
                    "project": landed,
                }))
            }
        }),
    );
}

fn register_storage_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    tools.register(ToolDefinition {
        name: "read_file".to_string(),
        description: "workspace 안 파일 read (UTF-8 텍스트).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        source: "core".to_string(),
    });
    let storage = h.storage.clone();
    tools.register_handler(
        "read_file",
        make_handler(move |args| {
            let storage = storage.clone();
            async move {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "path")]))?
                    .to_string();
                let path = crate::utils::hub_context::confine_hub_path(&args, &path)?;
                let content = storage.read(&path).await?;
                Ok(serde_json::json!({"path": path, "content": content}))
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "write_file".to_string(),
        description: "workspace 안 파일 write (디렉토리 자동 생성).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"}
            },
            "required": ["path", "content"]
        }),
        source: "core".to_string(),
    });
    let storage = h.storage.clone();
    tools.register_handler(
        "write_file",
        make_handler(move |args| {
            let storage = storage.clone();
            async move {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "path")]))?
                    .to_string();
                let content = args
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "content")]))?
                    .to_string();
                let path = crate::utils::hub_context::confine_hub_path(&args, &path)?;
                storage.write(&path, &content).await?;
                Ok(serde_json::json!({"path": path, "written": content.len()}))
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "list_dir".to_string(),
        description: "workspace 디렉토리 entry 나열.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        source: "core".to_string(),
    });
    let storage = h.storage.clone();
    tools.register_handler(
        "list_dir",
        make_handler(move |args| {
            let storage = storage.clone();
            async move {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "path")]))?
                    .to_string();
                let path = crate::utils::hub_context::confine_hub_path(&args, &path)?;
                let entries = storage.list_dir(&path).await?;
                let json: Vec<serde_json::Value> = entries
                    .into_iter()
                    .map(|e| serde_json::json!({"name": e.name, "isDirectory": e.is_directory}))
                    .collect();
                Ok(serde_json::json!({"path": path, "entries": json}))
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "delete_file".to_string(),
        description: "workspace 안 파일 또는 디렉토리 삭제 (recursive).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        source: "core".to_string(),
    });
    let storage = h.storage.clone();
    tools.register_handler(
        "delete_file",
        make_handler(move |args| {
            let storage = storage.clone();
            async move {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "path")]))?
                    .to_string();
                let path = crate::utils::hub_context::confine_hub_path(&args, &path)?;
                storage.delete(&path).await?;
                Ok(serde_json::json!({"deleted": path}))
            }
        }),
    );
}

/// cron(스케줄) 도메인 도구 — schedule_task(등록) / list_cron_jobs(목록) / cancel_cron_job(해제).
/// 도메인 구분: **cron = 스케줄**(ScheduleManager, 예약·반복) ↔ **task = 파이프라인**
/// (run_task = TaskManager.execute_pipeline, 즉시 1회). MCP 서버도 같은 이름으로 통일됨
/// (옛 MCP 의 list_tasks/cancel_task 는 ScheduleManager 백엔드인데 task 이름을 쓴 오명 → cron 통일).
fn register_schedule_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    tools.register(ToolDefinition {
        name: "list_cron_jobs".to_string(),
        description: "등록된 cron / 1회 예약 / delay 잡 목록.".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        source: "core".to_string(),
    });
    let schedule = h.schedule.clone();
    tools.register_handler(
        "list_cron_jobs",
        make_handler(move |args| {
            let schedule = schedule.clone();
            async move {
                // hub 면 주입된 owner 로 스코프(args-based, CURRENT_HUB 아님) — owner 버리고 list() 호출해 전 테넌트 크론 노출하던 누수(CRON-1) fix
                let owner = args.get("owner").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                let jobs = match owner { Some(o) => schedule.list_by_owner(Some(o)), None => schedule.list() };
                Ok(serde_json::to_value(jobs).unwrap_or_default())
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "cancel_cron_job".to_string(),
        description: "cron 잡 해제.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"jobId": {"type": "string"}},
            "required": ["jobId"]
        }),
        source: "core".to_string(),
    });
    let schedule = h.schedule.clone();
    tools.register_handler(
        "cancel_cron_job",
        make_handler(move |args| {
            let schedule = schedule.clone();
            async move {
                let job_id = args
                    .get("jobId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "jobId")]))?
                    .to_string();
                // 주입된 owner 로 스코프 (admin=None=무검사, hub=자기 잡만). latent 방어 (지금 hub 차단이라 미도달).
                let owner = args.get("owner").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                schedule.cancel_owned(&job_id, owner).await?;
                Ok(serde_json::json!({"cancelled": job_id}))
            }
        }),
    );

    tools.register(ToolDefinition {
        name: "schedule_task".to_string(),
        description: "cron 잡 등록 — 특정 시각·주기에 작업을 자동 실행(스케줄). 날짜만 기록할 거면 sysmod_calendar(캘린더)를 써라. cronTime (반복) / runAt (1회 예약) / delaySec (N초 후) 중 하나 필수.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "jobId": {"type": "string"},
                "targetPath": {"type": "string", "description": "executionMode=agent 면 'agent'. 인라인 파이프라인은 pipeline 필드 사용(targetPath 는 라벨). 'rebake:<slug>' = 그 페이지의 module 블록 바인딩을 재실행해 데이터만 갱신(LLM 0 — 정기 갱신 페이지의 표준)"},
                "cronTime": {"type": "string", "description": "반복 cron (분 시 일 월 요일). 하루 여러 시각 = 한 잡으로: 분이 같으면 필드 리스트('0 8,20 * * *' = 08:00·20:00), 분이 다르면 '|' 로 표현식 병기('0 2 * * * | 55 16 * * *' = 02:00·16:55) — 별도 잡 분리 불필요"},
                "runAt": {"type": "string"},
                "delaySec": {"type": "integer"},
                "title": {"type": "string"},
                "description": {"type": "string"},
                "executionMode": {"type": "string", "enum": ["pipeline", "agent"], "description": "매 trigger 같은 절차=pipeline(권장 — 런타임 LLM 0 또는 합성 1회) / 매 trigger 런타임 판단 필요=agent"},
                "pipeline": {"type": "array", "description": "Pipeline steps. The step grammar is NOT published here — call get_tool_schema(\"schedule_task\") for it and write the steps from that, never from memory."},
                "agentPrompt": {"type": "string", "description": "executionMode=agent 일 때 매 trigger 받는 자연어 지시문"}
            },
            "required": ["jobId", "targetPath"]
        }),
        source: "core".to_string(),
    });
    let schedule = h.schedule.clone();
    tools.register_handler(
        "schedule_task",
        make_handler(move |args| {
            let schedule = schedule.clone();
            async move {
                #[derive(serde::Deserialize)]
                struct Args {
                    #[serde(rename = "jobId")]
                    job_id: String,
                    #[serde(rename = "targetPath")]
                    target_path: String,
                    #[serde(flatten)]
                    opts: CronScheduleOptions,
                }
                let parsed: Args = serde_json::from_value(args)
                    .map_err(|e| format!("schedule_task args: {e}"))?;
                schedule
                    .schedule(&parsed.job_id, &parsed.target_path, parsed.opts)
                    .await?;
                Ok(serde_json::json!({"scheduled": parsed.job_id}))
            }
        }),
    );
}

fn register_media_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // search_media is registered by AiManager::register_action_catalog_tools (semantic —
    // prompt-meaning search over the media store). Same shadowing hazard as search_skills:
    // registering a version here would overwrite the semantic one (builder runs first).

    // image_gen — AI 가 호출하는 비동기 이미지 생성 도구.
    // start_generate 호출 → 즉시 placeholder slug/url 반환 → AI 가 즉시 save_page 설정할 수 있음.
    // 사용자 페이지 reload 시 placeholder → 실제 이미지로 자동 swap (디스크 파일 교체).
    // 옛 TS image_gen 도구 1:1 — referenceImage (slug/url/base64) image-to-image 자동 활성.
    tools.register(ToolDefinition {
        name: "image_gen".to_string(),
        description: "Generate an image and get back a URL you can use anywhere an image URL is \
                      accepted — a component you emit in chat (e.g. a listening card's `image`, an \
                      `image` block, a gallery), or a saved page. **This is the image generator: use \
                      it whenever the user asks for a picture/photo/illustration, not only for pages.** \
                      Returns immediately with a placeholder URL that is swapped for the finished \
                      image, so you can emit the component or save the page in the same turn without \
                      waiting. Set `referenceImage` (slug/url/base64) for image-to-image. NOT for \
                      mathematical function graphs (y=x², sin x, cubic curves…): the `function_plot` \
                      render component draws those exactly and instantly — generated images of graphs \
                      are slow and often mathematically wrong. If image generation is not configured \
                      the call returns an error — report that you could not produce the image rather \
                      than describing one you did not create."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "required": ["prompt"],
            "properties": {
                "prompt": {"type": "string", "description": "이미지 설명 (영어 권장). 스타일·구도·색감·텍스트 힌트 포함."},
                "size": {"type": "string", "enum": ["1024x1024", "1536x1024", "1024x1536", "auto"]},
                "quality": {"type": "string", "enum": ["low", "medium", "high"]},
                "filenameHint": {"type": "string", "description": "파일명 힌트"},
                "aspectRatio": {"type": "string", "description": "16:9 / 1:1 / 4:5 / 3:2 등 — 지정 시 sharp 가 focusPoint 전략으로 crop"},
                "focusPoint": {"description": "'attention' / 'entropy' / 'center' 또는 {x, y} 객체"},
                "count": {
                    "type": "integer",
                    "description": "How many pictures to draw, 1 to 8 (default 1). Several in ONE call, not several calls: the parts of one set are drawn in the same context and so match each other, which separate calls cannot promise — this is how a multi-sheet animation cycle keeps one character. Returns `urls`, one per picture, in the order drawn."
                },
                "referenceImage": {
                    "type": "object",
                    "description": "image-to-image 변환용 참조 이미지. slug/url/base64 중 하나",
                    "properties": {
                        "slug": {"type": "string", "description": "갤러리 미디어 slug (search_media 결과)"},
                        "url": {"type": "string", "description": "미디어 URL 또는 외부 https URL"},
                        "base64": {"type": "string", "description": "base64 또는 data URI"}
                    }
                }
            }
        }),
        source: "core".to_string(),
    });
    let media = h.media.clone();
    let module = h.module.clone();
    tools.register_handler(
        "image_gen",
        make_handler(move |args| {
            let media = media.clone();
            let module = module.clone();
            async move { image_gen_call(&media, &module, &args).await }
        }),
    );

    // regenerate_image — 갤러리 슬러그의 메타 (prompt/model/size/aspectRatio) 그대로 재실행.
    // 옛 TS regenerateImageBySlug 1:1 — sync (existing_slug 미사용, 새 slug 발급).
    tools.register(ToolDefinition {
        name: "regenerate_image".to_string(),
        description: "갤러리 이미지 재생성 — 기존 slug 의 prompt/model/size/aspectRatio 메타 그대로 재실행. \
                      prompt 미설정된 레거시 레코드는 재생성 불가 (error 반환).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "required": ["slug"],
            "properties": {
                "slug": {"type": "string", "description": "재생성 대상 슬러그 (search_media 결과)"}
            }
        }),
        source: "core".to_string(),
    });
    let media = h.media.clone();
    tools.register_handler(
        "regenerate_image",
        make_handler(move |args| {
            let media = media.clone();
            async move {
                let slug = args
                    .get("slug")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "slug")]))?
                    .to_string();
                // hubOwner (injected for hub turns) → owner-scoped regen. admin (None) = unscoped.
                let (result, regen_from) =
                    media.regenerate_image_owned(&slug, args.get("hubOwner").and_then(|v| v.as_str())).await?;
                let mut value = serde_json::to_value(&result).unwrap_or_default();
                if let serde_json::Value::Object(ref mut map) = value {
                    map.insert(
                        "regenFrom".to_string(),
                        serde_json::Value::String(regen_from),
                    );
                }
                Ok(value)
            }
        }),
    );
}

/// JSON args → GenerateImageInput. image_gen / regenerate 공통.
/// image_gen, answered by whoever comes first in the order of its capability.
///
/// `system/capabilities.json` names image_gen the built-in provider of `image-generation`; a module
/// joins by declaring that capability and a `capabilityAction` (see `ModuleManager::serve_capability`).
/// The user's saved order decides; unranked, the built-in stays first. A provider that fails hands
/// the call to the next — the built-in without an image model configured, a module that held no
/// place. FC and MCP both call this, so the two cannot route differently.
pub async fn image_gen_call(
    media: &Arc<crate::managers::media::MediaManager>,
    module: &crate::managers::module::ModuleManager,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    use crate::capabilities::ProviderLocation;
    let order = module.builtin_route("image_gen").await;
    if order.is_empty() {
        return builtin_image_gen(media, args).await;
    }
    let mut errors: Vec<String> = Vec::new();
    for p in order {
        let answer = if p.location == ProviderLocation::Builtin {
            builtin_image_gen(media, args).await
        } else {
            module.serve_capability("image_gen", &p.module_name, args).await
        };
        match answer {
            Ok(v) => return Ok(v),
            Err(e) => errors.push(e),
        }
    }
    Err(errors.join(" | "))
}

/// The built-in answer: the configured image model, through the media store.
async fn builtin_image_gen(
    media: &Arc<crate::managers::media::MediaManager>,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let input = parse_generate_image_input(args)?;
    let reserved = media.start_generate(input).await?;
    let (slug, url) = reserved.first().cloned().unwrap_or_default();
    let urls: Vec<String> = reserved.iter().map(|(_, u)| u.clone()).collect();
    // The `next` line is consumption-point steering: solar-pro4 answered a successful
    // start by calling image_gen AGAIN with the identical prompt (2026-08-09 logo turn,
    // two generations billed for one request) — the result itself has to say the job
    // is done and what the one remaining step is.
    Ok(serde_json::json!({
        "slug": slug,
        "url": url,
        // One url per picture asked for, in the order they were drawn.
        "urls": urls,
        "status": "rendering",
        "message": "이미지 생성 시작됨 — placeholder URL 반환. 페이지 reload 시 실제 이미지로 자동 swap.",
        "next": "Generation has ALREADY started — do NOT call image_gen again for this request (a second call bills a second image). Embed this exact url in an image block now; the UI shows a generating card and swaps in the finished image by itself."
    }))
}

fn parse_generate_image_input(
    args: &serde_json::Value,
) -> Result<crate::managers::media::GenerateImageInput, String> {
    use crate::managers::media::{GenerateImageInput, ReferenceImageInput};
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "prompt")]))?
        .to_string();
    let size = args.get("size").and_then(|v| v.as_str()).map(String::from);
    let quality = args
        .get("quality")
        .and_then(|v| v.as_str())
        .map(String::from);
    let filename_hint = args
        .get("filenameHint")
        .and_then(|v| v.as_str())
        .map(String::from);
    let aspect_ratio = args
        .get("aspectRatio")
        .and_then(|v| v.as_str())
        .map(String::from);
    let focus_point = args.get("focusPoint").cloned();
    let model = args.get("model").and_then(|v| v.as_str()).map(String::from);
    let reference_image = args.get("referenceImage").and_then(|r| r.as_object()).map(|obj| {
        ReferenceImageInput {
            slug: obj.get("slug").and_then(|v| v.as_str()).map(String::from),
            url: obj.get("url").and_then(|v| v.as_str()).map(String::from),
            base64: obj.get("base64").and_then(|v| v.as_str()).map(String::from),
        }
    });
    let hub_owner = args.get("hubOwner").and_then(|v| v.as_str()).map(String::from);
    let count = args
        .get("count")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, 8) as u32);
    Ok(GenerateImageInput {
        prompt,
        size,
        quality,
        model,
        filename_hint,
        scope: None,
        aspect_ratio,
        focus_point,
        reference_image,
        hub_owner,
        count,
    })
}

fn register_conversation_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    tools.register(ToolDefinition {
        name: "search_history".to_string(),
        description: "Search prior conversations (semantic, owner-scoped) — returns matching Q&A from the caller's own history.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer"}
            }
        }),
        source: "core".to_string(),
    });
    let conversation = h.conversation.clone();
    tools.register_handler(
        "search_history",
        make_handler(move |args| {
            let conversation = conversation.clone();
            async move {
                // owner injected by ai.rs hub injection ("hub:<inst>:<sess>") → scopes the semantic
                // search to the visitor's own conversations. admin = "admin". Mirrors the MCP
                // SearchHistoryHandler (no drift). Old code hardcoded list("admin") = cross-tenant leak.
                let owner = args.get("owner").and_then(|v| v.as_str()).unwrap_or("admin").to_string();
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let opts = crate::managers::conversation::SearchHistoryOpts {
                    current_conv_id: args.get("currentConvId").and_then(|v| v.as_str()).map(String::from),
                    // The model asked for this search, so nothing is hidden from it — only the
                    // ambient path excludes, and only because it already prepends that conversation.
                    exclude_conv_id: None,
                    limit: args.get("limit").and_then(|v| v.as_u64()).map(|n| n as usize),
                    within_days: args.get("withinDays").and_then(|v| v.as_i64()),
                    min_score: args.get("minScore").and_then(|v| v.as_f64()).map(|v| v as f32),
                    include_blocks: args.get("includeBlocks").and_then(|v| v.as_bool()).unwrap_or(false),
                };
                let matches = conversation.search_history(&owner, &query, opts).await?;
                let mut out = crate::managers::conversation::describe_history_matches(matches);
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("success".to_string(), serde_json::Value::Bool(true));
                }
                Ok(out)
            }
        }),
    );

    // list_conversations + read_conversation — the two steps above search_history.
    //
    // search_history matches ONE message, so a hit on a long exchange came back as a fragment with
    // no way to widen: a 20-question game (40 short turns, only one of which names the game) was
    // unreachable unless the user already knew a rare word inside it. These make the same ladder the
    // module tools use — index, then detail: list sessions, then read the range that matters.
    let conversation = h.conversation.clone();
    tools.register(ToolDefinition {
        name: "list_conversations".to_string(),
        description: "List the caller's own chat sessions (newest first) — id, title and times. A \
            session holds many messages; the title is taken from its opening line, so it often does \
            not name what the session is about. Use this when search_history returns fragments or \
            nothing: narrow by time with since/until, then read the session with read_conversation."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer", "description": "max sessions to return (default 30)"},
                // A question about a period ("last year", "last night") wants a time window, and
                // without one the only lever was a bigger limit plus reading the dates — which stops
                // working as sessions accumulate.
                "since": {"type": "string", "description": "only sessions active at or after this time — YYYY-MM-DD (read as UTC) or epoch ms; for a local-day window pass epoch ms"},
                "until": {"type": "string", "description": "only sessions active before this time — YYYY-MM-DD (read as UTC) or epoch ms"}
            }
        }),
        source: "core".to_string(),
    });
    tools.register_handler(
        "list_conversations",
        make_handler(move |args| {
            let conversation = conversation.clone();
            async move {
                // owner injected by ai.rs (hub visitors see only their own) — mirrors search_history.
                let owner = args.get("owner").and_then(|v| v.as_str()).unwrap_or("admin").to_string();
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(30)
                    .clamp(1, 200);
                let since = crate::utils::time::parse_time_bound(args.get("since"));
                let until = crate::utils::time::parse_time_bound(args.get("until"));
                let mut rows = conversation.list(&owner);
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
                    "total": total_all,
                    "matched": matched,
                    "returned": rows.len(),
                    "conversations": rows,
                }))
            }
        }),
    );

    let conversation = h.conversation.clone();
    tools.register(ToolDefinition {
        name: "read_conversation".to_string(),
        description: "Read a range of messages from one of the caller's own sessions, in order. \
            Pass the convId from search_history or list_conversations. `from`/`to` are message \
            indices (`to` exclusive, omit for the end); search_history's msgIdx tells you where a \
            match sits, so read around it. Long ranges are cut at a character cap and the response \
            says where to resume (nextFrom). Text folds a chart or table's rows to a marker like \
            `[StockChart data 63행]`; includeBlocks returns those rows."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "required": ["convId"],
            "properties": {
                "convId": {"type": "string"},
                "from": {"type": "integer", "description": "first message index (default 0)"},
                "to": {"type": "integer", "description": "end index, exclusive (default: end of session)"},
                "maxChars": {"type": "integer", "description": "character cap for the window (default 12000)"},
                // The rows are in the stored message, so this reads back the values that were shown
                // rather than fetching current ones — the distinction that matters for a snapshot.
                "includeBlocks": {"type": "boolean", "description": "also return the render blocks (chart/table rows) each message carries, as they were shown"}
            }
        }),
        source: "core".to_string(),
    });
    tools.register_handler(
        "read_conversation",
        make_handler(move |args| {
            let conversation = conversation.clone();
            async move {
                let owner = args.get("owner").and_then(|v| v.as_str()).unwrap_or("admin").to_string();
                let conv_id = args
                    .get("convId")
                    .or_else(|| args.get("conversationId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if conv_id.is_empty() {
                    return Err(crate::i18n::t("core.error.tool.conversation_id_required", None, &[]));
                }
                let from = args.get("from").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let to = args.get("to").and_then(|v| v.as_u64()).map(|n| n as usize);
                let max_chars = args
                    .get("maxChars")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(12_000)
                    .clamp(500, 60_000);
                let include_blocks = args
                    .get("includeBlocks")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match conversation.read_messages(&owner, &conv_id, from, to, max_chars, include_blocks) {
                    Some(window) => {
                        let mut out = serde_json::to_value(window).unwrap_or_default();
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("success".to_string(), serde_json::Value::Bool(true));
                        }
                        Ok(out)
                    }
                    // The id is wrong or belongs to someone else — same answer either way, and the
                    // next step is named rather than left to guesswork.
                    None => Err(crate::i18n::t(
                        "core.error.tool.conversation_not_found",
                        None,
                        &[("id", conv_id.as_str())],
                    )),
                }
            }
        }),
    );

    // search_memory — unified recall across history + Recall (entities/facts/events) + Library in
    // one call (RetrievalEngine — the same merge that auto-injects when the AI-assistant toggle is
    // on). Built here from the handler's own managers so the AI can trigger it on demand; no shared
    // state with AiManager's instance.
    let engine = Arc::new(
        crate::managers::ai::retrieval_engine::RetrievalEngine::new()
            .with_conversation(h.conversation.clone())
            .with_entity(h.entity.clone())
            .with_episodic(h.episodic.clone())
            .with_library(h.library.clone()),
    );
    tools.register(ToolDefinition {
        name: "search_memory".to_string(),
        description: "Unified recall — searches conversation history + Recall (entities/facts/events) \
            + Library in one call and returns the merged relevant context for a query. Use this to \
            look up what you know across all memory sources at once (same retrieval that auto-injects \
            when the AI-assistant toggle is on). For a single source, use search_history / \
            search_entities / search_library instead."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "query": {"type": "string"} },
            "required": ["query"]
        }),
        source: "core".to_string(),
    });
    tools.register_handler(
        "search_memory",
        make_handler(move |args| {
            let engine = engine.clone();
            async move {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "search_memory: query required".to_string())?;
                let opts = crate::managers::ai::retrieval_engine::RetrieveOpts {
                    query: query.to_string(),
                    owner: args.get("owner").and_then(|v| v.as_str()).map(String::from),
                    current_conv_id: args
                        .get("currentConvId")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    ..Default::default()
                };
                let result = engine.retrieve(&opts).await;
                Ok(serde_json::json!({
                    "context": result.context_summary,
                    "stats": serde_json::to_value(result.stats).unwrap_or_default(),
                }))
            }
        }),
    );
}

fn register_entity_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // save_entity — name+type upsert
    tools.register(ToolDefinition {
        name: "save_entity".to_string(),
        description: "The identity of a tracked subject — one thing you will want to recall later. `name` is the BARE NOUN for the thing itself, never what it is doing, its state, a plan or method applied to it, a period, or any other qualifier — those are facts (save_entity_fact). Self-check: if the name reads as 'THING + descriptor', keep only the thing and move the descriptor to a fact. Name and aliases are the dedup key, so a qualifier baked into the name silently splits one subject in two and breaks recall.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Full canonical name of the subject — never an abbreviation, code/ticker, or the subject combined with an attribute. Name + aliases is the dedup key, so keep it stable across mentions."},
                "aliases": {"type": "array", "items": {"type": "string"}, "description": "Every alternative form of the same subject — abbreviations, codes, alternate spellings, language variants. Listing them here merges later mentions into one entity instead of creating duplicates."},
                "metadata": {"type": "object"}
            },
            "required": ["name"]
        }),
        source: "core".to_string(),
    });
    let entity = h.entity.clone();
    tools.register_handler(
        "save_entity",
        make_handler(move |args| {
            let entity = entity.clone();
            async move {
                #[derive(serde::Deserialize)]
                struct Args {
                    name: String,
                    // 엔티티 type 은 휴면(선택) — 스키마에서 뺐으므로 보통 미전송, 와도 받되 기본은 빈 문자열.
                    #[serde(rename = "type", default)]
                    entity_type: String,
                    #[serde(default)]
                    aliases: Vec<String>,
                    #[serde(default)]
                    metadata: Option<serde_json::Value>,
                    // AiManager 안에서 hub_context 가 있을 때 자동 주입 (visitor 자료 격리).
                    #[serde(default)]
                    owner: Option<String>,
                }
                let parsed: Args = serde_json::from_value(args)
                    .map_err(|e| format!("save_entity args: {e}"))?;
                let (id, created) = entity
                    .save_entity(SaveEntityInput {
                        name: parsed.name,
                        entity_type: parsed.entity_type,
                        aliases: parsed.aliases,
                        metadata: parsed.metadata,
                        source_conv_id: None,
                        dedup_threshold: Some(0.92),
                        owner: parsed.owner,
                    })
                    .await?;
                Ok(serde_json::json!({"id": id, "created": created}))
            }
        }),
    );

    // save_entity_fact — entity timeline 저장
    tools.register(ToolDefinition {
        name: "save_entity_fact".to_string(),
        description: "A durable statement about a tracked entity — something still true OUTSIDE this conversation (state, attribute, decision, position, goal). NEVER conversation activity ('the user asked X'): a fact has to stand on its own later. Put figures and dates in `content`. `factType` groups an entity's facts, so REUSE the labels already in <TRACKED_ENTITIES>/timeline. supersede=true when this is a new VALUE of a state the entity already has (the old one retires into history). explicit=true only when the user asked to remember. Numeric time series (price history) do not belong here.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "entityId": {"type": "integer"},
                "content": {"type": "string", "description": "1-2 natural sentences, self-sufficient later (state figures/dates/outcome when present)"},
                "factType": {"type": "string", "description": "kind of statement — reuse the entity's existing labels so the same kind groups together"},
                "occurredAt": {"type": "integer"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "supersede": {"type": "boolean", "description": "true = new value of a state this entity already has (same factType) — retire the previous value into history"},
                "explicit": {"type": "boolean", "description": "true ONLY when the user explicitly asked to remember this"},
                "confidence": {"type": "number", "description": "0-1 promotion score override (omit normally)"}
            },
            "required": ["entityId", "content"]
        }),
        source: "core".to_string(),
    });
    let entity = h.entity.clone();
    tools.register_handler(
        "save_entity_fact",
        make_handler(move |args| {
            let entity = entity.clone();
            async move {
                let parsed: SaveFactInput = SaveFactInput {
                    entity_id: args
                        .get("entityId")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "entityId")]))?,
                    content: args
                        .get("content")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "content")]))?
                        .to_string(),
                    fact_type: args
                        .get("factType")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    occurred_at: args.get("occurredAt").and_then(|v| v.as_i64()),
                    tags: args
                        .get("tags")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default(),
                    source_conv_id: None,
                    ttl_days: args.get("ttlDays").and_then(|v| v.as_i64()),
                    dedup_threshold: args.get("dedupThreshold").and_then(|v| v.as_f64()),
                    owner: args.get("owner").and_then(|v| v.as_str()).map(String::from),
                    supersede: args.get("supersede").and_then(|v| v.as_bool()).unwrap_or(false),
                    explicit: args.get("explicit").and_then(|v| v.as_bool()).unwrap_or(false),
                    confidence: args.get("confidence").and_then(|v| v.as_f64()),
                };
                let (id, skipped, sim) = entity.save_fact(parsed).await?;
                Ok(serde_json::json!({"id": id, "skipped": skipped, "similarity": sim}))
            }
        }),
    );

    // search_entities
    tools.register(ToolDefinition {
        name: "search_entities".to_string(),
        description: "Search tracked entities (subjects the user asked to remember or the system observed — people, companies, stocks, projects) by name/alias/type, semantic. Use when the user references a subject you might already know. Next step: search_entity_facts for its durable facts, search_events for related events.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "type": {"type": "string"},
                "limit": {"type": "integer"}
            }
        }),
        source: "core".to_string(),
    });
    let entity = h.entity.clone();
    tools.register_handler(
        "search_entities",
        make_handler(move |args| {
            let entity = entity.clone();
            async move {
                let opts: EntitySearchOpts = serde_json::from_value(args)
                    .map_err(|e| format!("search_entities args: {e}"))?;
                let result = entity.search_entities(opts).await?;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );

    // get_entity_timeline
    tools.register(ToolDefinition {
        name: "get_entity_timeline".to_string(),
        description: "Entity 의 fact timeline (occurredAt 또는 createdAt 순).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "entityId": {"type": "integer"},
                "limit": {"type": "integer"},
                "orderBy": {"type": "string", "enum": ["occurredAt", "createdAt"]}
            },
            "required": ["entityId"]
        }),
        source: "core".to_string(),
    });
    let entity = h.entity.clone();
    tools.register_handler(
        "get_entity_timeline",
        make_handler(move |args| {
            let entity = entity.clone();
            async move {
                let entity_id = args
                    .get("entityId")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "entityId")]))?;
                let opts = TimelineOpts {
                    limit: args
                        .get("limit")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    offset: args
                        .get("offset")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    order_by: args
                        .get("orderBy")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    owner: args.get("owner").and_then(|v| v.as_str()).map(String::from),
                    include_inactive: false, // tools see promoted, active facts only
                };
                let result = entity.get_entity_timeline(entity_id, opts)?;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );

    // search_entity_facts
    tools.register(ToolDefinition {
        name: "search_entity_facts".to_string(),
        description: "Search durable facts attached to entities (states, attributes, decisions — e.g. an average purchase price) — query + entityId/factType/tags/time-range filters. Use to look up what is known about a subject BEFORE answering from memory; superseded/low-confidence facts are filtered automatically.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "entityId": {"type": "integer"},
                "factType": {"type": "string"},
                "limit": {"type": "integer"}
            }
        }),
        source: "core".to_string(),
    });
    let entity = h.entity.clone();
    tools.register_handler(
        "search_entity_facts",
        make_handler(move |args| {
            let entity = entity.clone();
            async move {
                let opts: FactSearchOpts = serde_json::from_value(args)
                    .map_err(|e| format!("search_entity_facts args: {e}"))?;
                let result = entity.search_facts(opts).await?;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );
}

fn register_episodic_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // save_event
    tools.register(ToolDefinition {
        name: "save_event".to_string(),
        description: "Record something that happened (or is scheduled) in the WORLD at a point in time and is worth recalling later — a trade executed, a release/announcement, a decision the user made, a project/life milestone. NEVER log conversation activity ('user asked about X', 'analysis was requested') — requests and Q&A already live in conversation history, not here. Reuse the same type label for the same kind of occurrence. Link entityIds so the event shows on those entities' timelines. Set explicit=true only when the user explicitly asked to remember it.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "type": {"type": "string", "description": "kind of occurrence — reuse existing labels"},
                "title": {"type": "string"},
                "description": {"type": "string"},
                "occurredAt": {"type": "integer"},
                "entityIds": {"type": "array", "items": {"type": "integer"}},
                "explicit": {"type": "boolean", "description": "true ONLY when the user explicitly asked to remember this"},
                "confidence": {"type": "number", "description": "0-1 promotion score override (omit normally)"}
            },
            "required": ["type", "title"]
        }),
        source: "core".to_string(),
    });
    let episodic = h.episodic.clone();
    tools.register_handler(
        "save_event",
        make_handler(move |args| {
            let episodic = episodic.clone();
            async move {
                #[derive(serde::Deserialize)]
                struct Args {
                    #[serde(rename = "type")]
                    event_type: String,
                    title: String,
                    #[serde(default)]
                    description: Option<String>,
                    #[serde(rename = "occurredAt", default)]
                    occurred_at: Option<i64>,
                    #[serde(rename = "entityIds", default)]
                    entity_ids: Vec<i64>,
                    #[serde(rename = "ttlDays", default)]
                    ttl_days: Option<i64>,
                    #[serde(rename = "dedupThreshold", default)]
                    dedup_threshold: Option<f64>,
                    // AiManager 가 hub_context 가 있으면 자동 주입.
                    #[serde(default)]
                    owner: Option<String>,
                    #[serde(default)]
                    explicit: bool,
                    #[serde(default)]
                    confidence: Option<f64>,
                }
                let parsed: Args = serde_json::from_value(args)
                    .map_err(|e| format!("save_event args: {e}"))?;
                let (id, skipped, sim) = episodic
                    .save_event(SaveEventInput {
                        event_type: parsed.event_type,
                        title: parsed.title,
                        description: parsed.description,
                        who: None,
                        context: None,
                        occurred_at: parsed.occurred_at,
                        entity_ids: parsed.entity_ids,
                        source_conv_id: None,
                        ttl_days: parsed.ttl_days,
                        dedup_threshold: parsed.dedup_threshold,
                        owner: parsed.owner,
                        explicit: parsed.explicit,
                        confidence: parsed.confidence,
                    })
                    .await?;
                Ok(serde_json::json!({"id": id, "skipped": skipped, "similarity": sim}))
            }
        }),
    );

    // search_events
    tools.register(ToolDefinition {
        name: "search_events".to_string(),
        description: "Search recorded events (things that happened or are scheduled in the world — announcements, fills, user life events) — query + type/who/entityId/time-range filters. Use for when-did-X-happen questions about tracked subjects.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "type": {"type": "string"},
                "entityId": {"type": "integer"},
                "limit": {"type": "integer"}
            }
        }),
        source: "core".to_string(),
    });
    let episodic = h.episodic.clone();
    tools.register_handler(
        "search_events",
        make_handler(move |args| {
            let episodic = episodic.clone();
            async move {
                let opts: EventSearchOpts = serde_json::from_value(args)
                    .map_err(|e| format!("search_events args: {e}"))?;
                let result = episodic.search_events(opts).await?;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );

    // list_recent_events
    tools.register(ToolDefinition {
        name: "list_recent_events".to_string(),
        description: "최근 사건 목록 (occurredAt DESC). type / who 필터 옵션.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "type": {"type": "string"},
                "who": {"type": "string"},
                "limit": {"type": "integer"}
            }
        }),
        source: "core".to_string(),
    });
    let episodic = h.episodic.clone();
    tools.register_handler(
        "list_recent_events",
        make_handler(move |args| {
            let episodic = episodic.clone();
            async move {
                let opts: ListRecentOpts = serde_json::from_value(args)
                    .map_err(|e| format!("list_recent_events args: {e}"))?;
                let result = episodic.list_recent_events(opts)?;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );
}

fn register_consolidation_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // get_memory_stats — 4-tier 통계 (어드민 health stats)
    tools.register(ToolDefinition {
        name: "get_memory_stats".to_string(),
        description: "Recall 통계 (entities / facts / events 총수 + byType 분포).".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        source: "core".to_string(),
    });
    let consolidation = h.consolidation.clone();
    tools.register_handler(
        "get_memory_stats",
        make_handler(move |args| {
            let consolidation = consolidation.clone();
            async move {
                // owner-scoped: under hub context, inject_hub_owner sets args.owner (hub scope);
                // for admin, absent means admin scope. Not a global sum.
                let owner = args.get("owner").and_then(|v| v.as_str());
                let stats = consolidation.get_memory_stats(owner)?;
                Ok(serde_json::to_value(stats).unwrap_or_default())
            }
        }),
    );

    // consolidate_conversation — LLM 자동 추출 (entity/fact/event 추가).
    // ConsolidationManager.set_ai_hook 설정된 후 활성.
    tools.register(ToolDefinition {
        name: "consolidate_conversation".to_string(),
        description: "대화 1개 LLM 후처리 → entity/fact/event 자동 추출 + 저장. Recall 자동 누적용.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string", "default": "admin"},
                "conversationId": {"type": "string"},
                "modelId": {"type": "string", "description": "(옵션) AI Assistant 모델 override"}
            },
            "required": ["conversationId"]
        }),
        source: "core".to_string(),
    });
    let consolidation = h.consolidation.clone();
    tools.register_handler(
        "consolidate_conversation",
        make_handler(move |args| {
            let consolidation = consolidation.clone();
            async move {
                let owner = args
                    .get("owner")
                    .and_then(|v| v.as_str())
                    .unwrap_or("admin")
                    .to_string();
                let conv_id = args
                    .get("conversationId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "conversationId")]))?
                    .to_string();
                let model_id = args
                    .get("modelId")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let outcome = consolidation
                    .consolidate_conversation(&owner, &conv_id, model_id.as_deref())
                    .await?;
                Ok(serde_json::to_value(outcome).unwrap_or_default())
            }
        }),
    );
}

fn register_module_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // run_module_action — the one rung every system module is executed through.
    //
    // A mechanism, not a capability: the twin of `execute` for user modules. Thirty-five
    // `sysmod_<name>` tools used to be published on both transports (15,942 characters of
    // always-resident list, measured 2026-08-15) for a surface `search_module_actions` already
    // answers — and publishing them was itself a way around the ladder, because a module visible
    // in the list can be called without discovering anything. Those tools stay REGISTERED, so
    // cached client lists, stored plans and pipelines that name them keep working; they simply
    // leave the published list.
    //
    // Registered here rather than beside the sysmod tools so there is one definition: the core
    // registry auto-syncs to hosted MCP, which is the rule the two transports kept breaking
    // ([[feedback_dual_tool_registry]]).
    tools.register(ToolDefinition {
        name: crate::managers::ai::sysmod_surface::MODULE_EXEC_TOOL.to_string(),
        description: crate::managers::ai::sysmod_surface::exec_description(),
        parameters: crate::managers::ai::sysmod_surface::exec_parameters(),
        source: "core".to_string(),
    });
    let module = h.module.clone();
    tools.register_handler(
        crate::managers::ai::sysmod_surface::MODULE_EXEC_TOOL,
        make_handler(move |args: serde_json::Value| {
            let module = module.clone();
            async move {
                let Some(name) = args
                    .get("module")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": "`module` is required. search_module_actions(query) returns it on every row.",
                    }));
                };
                let name = name.to_string();
                // Hub visitors reach the rung (it is a mechanism), so the allowlist is applied to
                // the module the call names. Without this the rung would be a way past the
                // per-module grant that the old per-module tool list enforced by omission.
                if !crate::utils::hub_context::module_permitted_for_args(&args, &name) {
                    return Ok(serde_json::json!({
                        "success": false,
                        "error": format!("이 hub 에서는 '{name}' 모듈을 사용할 수 없습니다."),
                    }));
                }
                // `module` addressed the rung, not the module — it must not reach the sandbox,
                // where input validation would reject it as an unexpected property.
                let mut payload = args.clone();
                if let Some(obj) = payload.as_object_mut() {
                    obj.remove("module");
                }
                let result = module.run(&name, &payload).await?;
                Ok(serde_json::to_value(&result).unwrap_or(serde_json::Value::Null))
            }
        }),
    );

    // list_system_modules
    tools.register(ToolDefinition {
        name: "list_system_modules".to_string(),
        description: "system/modules/ 디렉토리 스캔 → config.json 기반 시스템 모듈 목록.".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        source: "core".to_string(),
    });
    let module = h.module.clone();
    tools.register_handler(
        "list_system_modules",
        make_handler(move |_args| {
            let module = module.clone();
            async move {
                let result = module.list_system_modules().await;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );

    // list_accounts — every registered brokerage account, across every module that has any.
    //
    // The registry was reachable one module at a time through `get_module_config`, which answers
    // "what accounts does kiwoom-trade have" but not "what accounts do I have" — and knowing which
    // modules to ask is itself not visible. Balances, deposits and returns are per-account, so a
    // question about the wrong one is answered confidently and wrongly.
    tools.register(ToolDefinition {
        name: "list_accounts".to_string(),
        description: concat!(
            "Every registered brokerage account, across all modules. Balances, deposits and returns ",
            "differ per account, so read this first and pass the alias you want as `account` — ",
            "omitting it runs as the primary account and silently answers about a different one. ",
            "Narrow with `mode` (real|mock) and `market` (kr|us…). Never returns credentials.",
        )
        .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "module": {"type": "string", "description": "Only this module's accounts."},
                "mode": {"type": "string", "description": "real or mock."},
                "market": {"type": "string", "description": "Only accounts that serve this market (kr / us …)."}
            }
        }),
        source: "core".to_string(),
    });
    let module = h.module.clone();
    tools.register_handler(
        "list_accounts",
        make_handler(move |args| {
            let module = module.clone();
            async move {
                let pick = |k: &str| {
                    args.get(k)
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                };
                let (m, mode, market) = (pick("module"), pick("mode"), pick("market"));
                let rows = module
                    .list_registered_accounts(m.as_deref(), mode.as_deref(), market.as_deref())
                    .await;
                Ok(serde_json::json!({"count": rows.len(), "accounts": rows}))
            }
        }),
    );

    // list_user_modules
    tools.register(ToolDefinition {
        name: "list_user_modules".to_string(),
        description: "user/modules/ 디렉토리 스캔 → 사용자 모듈 목록.".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        source: "core".to_string(),
    });
    let module = h.module.clone();
    tools.register_handler(
        "list_user_modules",
        make_handler(move |_args| {
            let module = module.clone();
            async move {
                let result = module.list_user_modules().await;
                Ok(serde_json::to_value(result).unwrap_or_default())
            }
        }),
    );

    // get_module_config — 특정 모듈의 config.json 반환
    tools.register(ToolDefinition {
        name: "get_module_config".to_string(),
        description: "특정 모듈의 config.json 조회 (system/modules/<name>/config.json 또는 user/modules/<name>/config.json).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "module name (alias: module)"},
                "module": {"type": "string", "description": "alias of name"},
                "scope": {"type": "string", "enum": ["system", "user"]}
            }
        }),
        source: "core".to_string(),
    });
    let module = h.module.clone();
    tools.register_handler(
        "get_module_config",
        make_handler(move |args| {
            let module = module.clone();
            async move {
                // Dialect absorb: sibling discovery tools (search_module_actions,
                // get_action_schema) all take `module`, so models routinely send it here
                // too (2026-07-13 실측 ×2) — accept both, `name` canonical.
                let name = args
                    .get("name")
                    .or_else(|| args.get("module"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "name")]))?
                    .to_string();
                let scope = args
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or("system");
                let result = module.get_module_config(scope, &name).await;
                let Some(mut config) = result else {
                    return Ok(serde_json::Value::Null);
                };
                // A module that declares `accounts` supports being called as one of several
                // registered accounts. The declaration says which credentials an account holds;
                // it cannot say which accounts exist (that is a vault write), so the registry is
                // merged in here — aliases and account numbers, never credentials.
                if config.get("accounts").is_some() {
                    let reg = module.account_registry(&name);
                    config["accounts"]["registered"] =
                        serde_json::to_value(&reg.accounts).unwrap_or_default();
                    if let Some(p) = reg.primary_entry() {
                        config["accounts"]["primary"] = serde_json::json!(p.id);
                    }
                }
                Ok(config)
            }
        }),
    );
}

fn register_mcp_tools(tools: &Arc<ToolManager>, h: &CoreToolHandlers) {
    // list_mcp_servers
    tools.register(ToolDefinition {
        name: "list_mcp_servers".to_string(),
        description: "The registered outside MCP servers: how each is reached, its name in the action index (mcp.<server>) and its tools' names.".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        source: "core".to_string(),
    });
    let mcp = h.mcp.clone();
    tools.register_handler(
        "list_mcp_servers",
        make_handler(move |_args| {
            let mcp = mcp.clone();
            async move { Ok(serde_json::Value::Array(mcp.servers_with_tools().await)) }
        }),
    );

    // mcp_call — 외부 MCP 서버 도구 호출 (stdio + SSE 설정, 2026-05-07).
    // MCP 서버 핸들러(McpCallHandler)와 이름 통일 — 옛 call_mcp_tool 명칭 폐기 (양 경로 mcp_call).
    tools.register(ToolDefinition {
        name: "mcp_call".to_string(),
        description: "Calls a tool of an outside MCP server: its server and tool, and its arguments as that tool's schema (get_action_schema, module mcp.<server>) gives them.".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "server": {"type": "string"},
                "tool": {"type": "string"},
                "arguments": {"type": "object"}
            },
            "required": ["server", "tool"]
        }),
        source: "core".to_string(),
    });
    let mcp = h.mcp.clone();
    tools.register_handler(
        "mcp_call",
        make_handler(move |args| {
            let mcp = mcp.clone();
            async move {
                let server = args
                    .get("server")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "server")]))?
                    .to_string();
                let tool = args
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| crate::i18n::t("core.error.ai.tool_arg_missing", None, &[("name", "tool")]))?
                    .to_string();
                let arguments = args
                    .get("arguments")
                    .cloned()
                    .unwrap_or(serde_json::json!({}));
                let result = mcp.call_tool(&server, &tool, &arguments).await?;
                Ok(result)
            }
        }),
    );
}

// Tests 이관 — `infra/tests/tool_registry_test.rs` (integration test).

/// `get_tool_schema` — the contract for a tool that publishes an open schema.
///
/// A published schema may be complete, or it may be open with a pointer to this. What it must
/// never be is a trimmed copy: a copy says "these are the parameters" while the validator wants
/// more, which is how propose_plan lost the `steps` item type and the parser refused the shape
/// the copy invited. So nothing is trimmed here — the pipeline grammar is 10,653 characters of
/// contract that most turns never open, and it is handed over whole, at the moment it is needed.
///
/// Safe because the pipeline is validated where it is registered, not by the published schema:
/// `CronScheduleOptions.pipeline` is `Option<Vec<PipelineStep>>`, so a malformed pipeline fails
/// `schedule_task` at registration rather than at 3am on its first fire.
///
/// Derived from the registry, so it cannot drift from what the tools actually accept.
fn register_tool_schema_tool(tools: &Arc<ToolManager>) {
    tools.register(ToolDefinition {
        name: "get_tool_schema".to_string(),
        description: "The full parameter contract for one tool. Some tools publish an open schema \
                      and say so — call this for those before writing the arguments, the same step \
                      as get_action_schema one level up. Never guess the shape of an open schema."
            .to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "required": ["tool"],
            "properties": {
                "tool": {"type": "string", "description": "tool name, exactly as published"}
            }
        }),
        source: "core".to_string(),
    });
    let weak = Arc::downgrade(tools);
    tools.register_handler(
        "get_tool_schema",
        make_handler(move |args| {
            let weak = weak.clone();
            async move {
                let name = args
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let Some(tm) = weak.upgrade() else {
                    return Err("tool registry unavailable".to_string());
                };
                let found = tm
                    .list(&crate::managers::tool::ToolListFilter { source: None, name_prefix: None })
                    .into_iter()
                    .find(|d| d.name == name);
                match found {
                    Some(d) => Ok(serde_json::json!({
                        "tool": d.name,
                        "description": d.description,
                        "parameters": d.parameters,
                    })),
                    // Names come from the published list, so a miss is a typo or a stale memory —
                    // say which names are near instead of leaving it to another round.
                    None => {
                        let near: Vec<String> = tm
                            .list(&crate::managers::tool::ToolListFilter { source: None, name_prefix: None })
                            .into_iter()
                            .map(|d| d.name)
                            .filter(|n| {
                                !name.is_empty() && (n.contains(&name) || name.contains(n.as_str()))
                            })
                            .take(5)
                            .collect();
                        Err(if near.is_empty() {
                            format!("no tool named '{name}'")
                        } else {
                            format!("no tool named '{name}' — did you mean {}?", near.join(", "))
                        })
                    }
                }
            }
        }),
    );
}

#[cfg(test)]
mod tts_timing_tests {
    use super::tts_timing;
    use crate::ports::{TtsLine, TtsWord};

    fn line(text: &str, start: f64, end: f64) -> TtsLine {
        TtsLine {
            speaker: None,
            text: text.to_string(),
            start,
            end,
            words: vec![TtsWord { word: text.to_string(), start, end }],
        }
    }

    /// The length is the last line's end, not the count of lines or their sum — a gap of silence
    /// between two lines belongs to the audio, and a caller fitting a 60-second video to it has to
    /// see the same number the file would report.
    #[test]
    fn the_timing_names_the_length_and_where_each_line_lands() {
        let out = tts_timing(&[
            line("첫 문장", 0.0, 2.5),
            line("둘째 문장", 3.25, 6.1234),
        ]);
        assert_eq!(out["seconds"], 6.123);
        let lines = out["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["text"], "둘째 문장");
        assert_eq!(lines[1]["at"], 3.25);
        assert_eq!(lines[1]["end"], 6.123);
    }

    /// An unaligned synthesis still answers — zero, not a missing field a caller has to guess at.
    #[test]
    fn no_alignment_is_zero_seconds_and_no_lines() {
        let out = tts_timing(&[]);
        assert_eq!(out["seconds"], 0.0);
        assert_eq!(out["lines"].as_array().unwrap().len(), 0);
    }
}
