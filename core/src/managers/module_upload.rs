//! Three doors from outside into a module that do not hold the admin key.
//!
//! - **`mcpAccess`** — a module-declared key. Whoever holds it reaches, over MCP, only the modules
//!   that declared the same secret name, and only through the executor and its schema rung. The
//!   API token stays what it is (one admin key); a helper outside gets a key that opens its own
//!   modules and nothing else.
//! - **`upload` + `_uploadSlots`** — a module hands out one-time upload addresses. A file posted to
//!   one lands in the media store, and the module's declared action is told where it went.
//! - **`publicStatus`** — one action whose output the module declares public. Served without a
//!   key, and cached briefly so the door cannot be used to start processes at will.
//! - **`_mediaPending` / `_mediaFailed`** — a slot's file is still being made somewhere else. The
//!   framework holds a place for it in the media store now (`status: "rendering"`, the final
//!   address), the upload to that slot fills it, and a reported failure closes it. A chat card
//!   on that address shows "being made" until then, as it does for image_gen.
//! - **`capabilityAction`** — the module answers a core tool's call when it comes first in the
//!   order of the tool's capability (image_gen → `image-generation`). The action gets the call as
//!   it was made and holds a place (`_mediaPending`); that place is what the tool hands back.
//!
//! Each is a declaration in config.json; the framework owns the mechanism only.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::ModuleManager;
#[allow(unused_imports)]
use crate::managers::media::IMediaIntakePort;
#[allow(unused_imports)]
use crate::ports::{IStoragePort, IVaultPort};
use crate::ports::ModuleOutput;

/// Ceiling for any single upload, whatever a module declares.
pub const UPLOAD_HARD_MAX_BYTES: usize = 50 * 1024 * 1024;
const UPLOAD_DEFAULT_TTL_SECS: i64 = 600;
const UPLOAD_MAX_TTL_SECS: i64 = 3600;
/// How long a held place is expected by default, and at most.
const PENDING_DEFAULT_WAIT_SECS: i64 = 1800;
const PENDING_MAX_WAIT_SECS: i64 = 6 * 3600;
/// How long one public status answer is reused. Anyone can knock on that door; at most one
/// module process per module per this interval is what the knocking can cost.
const PUBLIC_STATUS_REUSE: Duration = Duration::from_secs(10);
/// A presented key shorter than this is not compared at all.
const MIN_KEY_LEN: usize = 16;

/// A module's `upload` declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadDecl {
    /// Action the framework runs once a file has landed: `{action, slot, media}`.
    pub action: String,
    pub max_bytes: usize,
    /// Accepted media types (lowercase, no parameters). Empty = the media store decides.
    pub types: Vec<String>,
}

pub fn parse_upload_decl(cfg: &Value) -> Option<UploadDecl> {
    let u = cfg.get("upload")?;
    let action = u.get("action")?.as_str()?.trim();
    if action.is_empty() {
        return None;
    }
    let max_bytes = u
        .get("maxBytes")
        .and_then(Value::as_u64)
        .map(|n| n.min(UPLOAD_HARD_MAX_BYTES as u64) as usize)
        .unwrap_or(UPLOAD_HARD_MAX_BYTES);
    let types = u
        .get("types")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some(UploadDecl { action: action.to_string(), max_bytes, types })
}

/// The secret name a module's `mcpAccess` declaration points at.
pub fn parse_mcp_access_secret(cfg: &Value) -> Option<String> {
    cfg.get("mcpAccess")?
        .get("secret")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The action a module's `publicStatus` declaration names.
pub fn parse_public_status_action(cfg: &Value) -> Option<String> {
    cfg.get("publicStatus")?
        .get("action")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// A slot (and a module name, where it goes into an address): 1-64 of `A-Z a-z 0-9 _ -`.
/// Nothing in an upload address needs escaping, and nothing in it can climb a path.
pub fn valid_slot(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// HMAC-SHA256 (RFC 2104) over `sha2`, which core already carries.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// `image/webp; charset=x` → `image/webp`.
fn media_type_of(content_type: &str) -> String {
    content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn same_secret(a: &str, b: &str) -> bool {
    subtle::ConstantTimeEq::ct_eq(a.as_bytes(), b.as_bytes()).into()
}

/// Why an upload was turned away — the HTTP status and a sentence the sender can act on.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadRefusal {
    pub status: u16,
    pub error: String,
}

fn refuse(status: u16, error: impl Into<String>) -> UploadRefusal {
    UploadRefusal { status, error: error.into() }
}

/// One upload at a time: the record check and the record write must not interleave, or two
/// retries of the same file would both store it.
fn upload_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

type StatusCache = HashMap<String, (Instant, Result<Value, u16>)>;

fn status_cache() -> &'static tokio::sync::Mutex<StatusCache> {
    static CACHE: OnceLock<tokio::sync::Mutex<StatusCache>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

impl ModuleManager {
    /// HMAC key behind signed upload addresses (module `upload` declarations). Machine-issued on first use.
    fn upload_signing_key(&self) -> String {
        let key = crate::vault_keys::VK_SYSTEM_UPLOAD_SIGNING_KEY;
        if let Some(v) = self.vault.get_secret(key).filter(|v| !v.is_empty()) {
            return v;
        }
        use rand::RngCore;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let secret = hex::encode(bytes);
        self.vault.set_secret(key, &secret);
        secret
    }

    /// Signature of one upload address: HMAC(key, "module\nslot\nexp"), lowercase hex.
    pub fn upload_signature(&self, module: &str, slot: &str, exp: i64) -> String {
        let msg = format!("{module}\n{slot}\n{exp}");
        hex::encode(hmac_sha256(self.upload_signing_key().as_bytes(), msg.as_bytes()))
    }

    /// The address a slot is handed out as. Relative — the MCP layer, which knows which host the
    /// caller reached, makes it absolute.
    pub fn upload_path(&self, module: &str, slot: &str, exp: i64) -> String {
        format!(
            "/api/upload/{module}/{slot}?exp={exp}&sig={}",
            self.upload_signature(module, slot, exp)
        )
    }

    /// `data._uploadSlots: [{slot, ttlSec?}]` → `data.uploadUrls: {slot: address}`.
    ///
    /// Never fails the run — the module's own answer stands — but never silent either: a slot it
    /// could not issue comes back as `data.uploadSlotsError`.
    pub(super) fn issue_declared_upload_slots(
        &self,
        module_name: &str,
        config: Option<&Value>,
        result: &mut ModuleOutput,
    ) {
        let Some(obj) = result.data.as_object_mut() else { return };
        let Some(decl) = obj.remove("_uploadSlots") else { return };
        let fail = |obj: &mut serde_json::Map<String, Value>, msg: String| {
            tracing::warn!(module = module_name, error = %msg, "[ModuleManager] upload slots not issued");
            obj.insert("uploadSlotsError".to_string(), Value::String(msg));
        };
        if config.and_then(parse_upload_decl).is_none() {
            return fail(
                obj,
                "_uploadSlots needs an `upload` declaration in config.json ({action, maxBytes?, types?})"
                    .to_string(),
            );
        }
        if !valid_slot(module_name) {
            return fail(obj, format!("module name {module_name:?} cannot go into an upload address"));
        }
        let items = match decl {
            Value::Array(a) => a,
            other => vec![other],
        };
        let mut urls = match obj.remove("uploadUrls") {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        let mut errors: Vec<String> = Vec::new();
        for item in items {
            let slot = item.get("slot").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !valid_slot(&slot) {
                errors.push(format!("slot {slot:?} must be 1-64 characters of A-Z a-z 0-9 _ -"));
                continue;
            }
            let ttl = item
                .get("ttlSec")
                .and_then(Value::as_i64)
                .unwrap_or(UPLOAD_DEFAULT_TTL_SECS)
                .clamp(1, UPLOAD_MAX_TTL_SECS);
            let exp = now_secs() + ttl;
            urls.insert(slot.clone(), Value::String(self.upload_path(module_name, &slot, exp)));
        }
        if !urls.is_empty() {
            obj.insert("uploadUrls".to_string(), Value::Object(urls));
        }
        if !errors.is_empty() {
            fail(obj, errors.join(" | "));
        }
    }

    /// `data._mediaPending: [{slot, contentType, waitSec?, name?}]` → a held place per slot,
    /// reported as `data.pendingMedia: [{slot, url, slug, contentType}]` in the order asked; with exactly one and no
    /// `data.media` of the module's own, it is also `data.media`, which makes it the turn's
    /// produced file. `data._mediaFailed: [{slot, error}]` → that slot's held place is marked
    /// failed. Holding the same slot twice answers with the first place.
    ///
    /// Like the slots: never fails the run, never silent — problems come back as
    /// `data.pendingMediaError`.
    pub async fn hold_declared_places(
        &self,
        module_name: &str,
        config: Option<&Value>,
        result: &mut ModuleOutput,
    ) {
        let Some(obj) = result.data.as_object_mut() else { return };
        let pending = obj.remove("_mediaPending");
        let failed = obj.remove("_mediaFailed");
        if pending.is_none() && failed.is_none() {
            return;
        }
        let as_list = |v: Option<Value>| match v {
            Some(Value::Array(a)) => a,
            Some(Value::Null) | None => Vec::new(),
            Some(other) => vec![other],
        };
        let pending = as_list(pending);
        let failed = as_list(failed);
        let mut errors: Vec<String> = Vec::new();
        let decl = config.and_then(parse_upload_decl);
        let intake = self.media_intake.lock().unwrap().clone();
        let mut held: Vec<(String, Value)> = Vec::new();

        if decl.is_none() {
            errors.push(
                "_mediaPending/_mediaFailed need an `upload` declaration in config.json — the place is filled through it"
                    .to_string(),
            );
        } else if intake.is_none() {
            errors.push("no media store is wired on this server".to_string());
        } else if !valid_slot(module_name) {
            errors.push(format!("module name {module_name:?} cannot hold a place"));
        }
        let ready = errors.is_empty();
        let (Some(decl), Some(intake)) = (decl, intake) else {
            if let Some(o) = result.data.as_object_mut() {
                o.insert("pendingMediaError".to_string(), Value::String(errors.join(" | ")));
            }
            return;
        };

        for item in if ready { pending } else { Vec::new() } {
            let slot = item.get("slot").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !valid_slot(&slot) {
                errors.push(format!("slot {slot:?} must be 1-64 characters of A-Z a-z 0-9 _ -"));
                continue;
            }
            if held.iter().any(|(s, _)| s == &slot) {
                continue;
            }
            let content_type =
                media_type_of(item.get("contentType").and_then(Value::as_str).unwrap_or(""));
            if content_type.is_empty() {
                errors.push(format!("slot {slot}: contentType is required — the place's address ends in it"));
                continue;
            }
            if !decl.types.is_empty() && !decl.types.contains(&content_type) {
                errors.push(format!(
                    "slot {slot}: {content_type} is not in this module's upload types ({})",
                    decl.types.join(", ")
                ));
                continue;
            }
            let record_path = format!("data/uploads/{module_name}/{slot}.json");
            let record: Option<Value> = self
                .storage
                .read(&record_path)
                .await
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok());
            if let Some(place) = record.as_ref().and_then(|r| r.get("reserved")) {
                held.push((slot, place.clone()));
                continue;
            }
            let wait = item
                .get("waitSec")
                .and_then(Value::as_i64)
                .unwrap_or(PENDING_DEFAULT_WAIT_SECS)
                .clamp(60, PENDING_MAX_WAIT_SECS);
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&slot)
                .to_string();
            let opts = crate::ports::MediaSaveOptions {
                filename_hint: Some(name),
                source: Some(format!("module:{module_name}")),
                ..Default::default()
            };
            match intake.reserve(&content_type, opts, (now_secs() + wait) * 1000).await {
                Ok(saved) => {
                    let place = json!({ "url": saved.url, "slug": saved.slug, "contentType": content_type });
                    let mut rec = record.unwrap_or_else(|| json!({}));
                    rec["reserved"] = place.clone();
                    rec["at"] = json!(now_secs());
                    if let Err(e) = self.storage.write(&record_path, &rec.to_string()).await {
                        tracing::warn!(module = module_name, slot = %slot, error = %e, "[ModuleManager] held place not recorded");
                    }
                    held.push((slot, place));
                }
                Err(e) => errors.push(format!("slot {slot}: the media store could not hold a place: {e}")),
            }
        }

        for item in if ready { failed } else { Vec::new() } {
            let slot = item.get("slot").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !valid_slot(&slot) {
                errors.push(format!("slot {slot:?} must be 1-64 characters of A-Z a-z 0-9 _ -"));
                continue;
            }
            let why = item
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("not made");
            let record_path = format!("data/uploads/{module_name}/{slot}.json");
            let slug = self
                .storage
                .read(&record_path)
                .await
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|r| r.get("reserved")?.get("slug")?.as_str().map(String::from));
            // No place was held for this slot — nothing shows it, nothing to close.
            let Some(slug) = slug else { continue };
            if let Err(e) = intake.fail(&slug, why).await {
                errors.push(format!("slot {slot}: could not mark the held place failed: {e}"));
            }
        }

        let Some(obj) = result.data.as_object_mut() else { return };
        if held.len() == 1 && !obj.contains_key("media") {
            obj.insert("media".to_string(), held[0].1.clone());
        }
        if !held.is_empty() {
            let list = held
                .into_iter()
                .map(|(slot, mut place)| {
                    place["slot"] = json!(slot);
                    place
                })
                .collect();
            obj.insert("pendingMedia".to_string(), Value::Array(list));
        }
        if !errors.is_empty() {
            tracing::warn!(module = module_name, error = %errors.join(" | "), "[ModuleManager] held places");
            obj.insert("pendingMediaError".to_string(), Value::String(errors.join(" | ")));
        }
    }

    /// Answer a core tool's call as a provider of its capability. The module's declared
    /// `capabilityAction` gets `{action, call}` — the call as it was made — and must hold a place
    /// for the file (`_mediaPending`); the places are what the tool hands back. Any other answer
    /// is a failure, and the caller moves on to the next provider.
    pub async fn serve_capability(&self, tool: &str, module: &str, call: &Value) -> Result<Value, String> {
        let action = self
            .module_config(module)
            .await
            .as_ref()
            .and_then(|c| c.get("capabilityAction"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .ok_or_else(|| format!("{module} declares no capabilityAction"))?;
        let out = self
            .run(module, &json!({ "action": action, "call": call }))
            .await
            .map_err(|e| format!("{module}: {e}"))?;
        if !out.success {
            return Err(format!("{module}: {}", out.error.unwrap_or_else(|| "failed".to_string())));
        }
        capability_reply(tool, module, &out.data)
    }

    /// Take one file posted to a signed address.
    ///
    /// Order: address → signature → body hash → what this address already holds → expiry → size
    /// → type → media store → the module's declared action. Retrying the same file at the same
    /// address answers with the first result; a different file there is a conflict. The record
    /// lives in `data/uploads/<module>/<slot>.json`, so a restart does not forget it.
    pub async fn accept_upload(
        &self,
        module: &str,
        slot: &str,
        exp: i64,
        sig: &str,
        content_type: &str,
        sha256: Option<&str>,
        body: Vec<u8>,
    ) -> Result<Value, UploadRefusal> {
        if !valid_slot(module) || !valid_slot(slot) {
            return Err(refuse(404, "no such upload address"));
        }
        let Some(decl) = self.module_config(module).await.as_ref().and_then(parse_upload_decl) else {
            return Err(refuse(404, format!("module {module:?} takes no uploads (no `upload` declaration)")));
        };
        let expected = self.upload_signature(module, slot, exp);
        if !same_secret(&expected, &sig.trim().to_ascii_lowercase()) {
            return Err(refuse(403, "signature does not match this address — use the address exactly as it was handed out"));
        }

        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(&body));
        if let Some(sent) = sha256.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
            if sent != digest {
                return Err(refuse(
                    400,
                    format!("X-Content-SHA256 does not match the body ({} bytes arrived)", body.len()),
                ));
            }
        }

        let _guard = upload_lock().lock().await;
        let record_path = format!("data/uploads/{module}/{slot}.json");
        let record: Option<Value> = self
            .storage
            .read(&record_path)
            .await
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        // A record with only a held place (`reserved`) has no file yet — not a conflict.
        if let Some(prev) = record.as_ref().and_then(|r| r.get("sha256")).and_then(Value::as_str) {
            if prev != digest {
                return Err(refuse(409, "this address already holds a different file"));
            }
            if let Some(resp) = record
                .as_ref()
                .filter(|r| r.get("done").and_then(Value::as_bool) == Some(true))
                .and_then(|r| r.get("response"))
            {
                return Ok(resp.clone());
            }
        }
        let reserved = record.as_ref().and_then(|r| r.get("reserved")).cloned();

        let media = match record.as_ref().and_then(|r| r.get("media")).cloned() {
            // Stored on an earlier try whose action did not finish — tell the module again.
            Some(m) => m,
            None => {
                if now_secs() > exp {
                    return Err(refuse(410, "this upload address has expired — take a new one from the module"));
                }
                if body.is_empty() {
                    return Err(refuse(400, "the body is empty"));
                }
                if body.len() > decl.max_bytes {
                    return Err(refuse(
                        413,
                        format!("{} bytes is over this module's limit of {} bytes", body.len(), decl.max_bytes),
                    ));
                }
                let media_type = media_type_of(content_type);
                if media_type.is_empty() {
                    return Err(refuse(415, "Content-Type is required"));
                }
                if !decl.types.is_empty() && !decl.types.contains(&media_type) {
                    return Err(refuse(
                        415,
                        format!("{media_type} is not accepted here (accepted: {})", decl.types.join(", ")),
                    ));
                }
                // Raster images are checked by their bytes at this door, as on the data-url door —
                // this file comes from outside.
                if media_type.starts_with("image/")
                    && crate::managers::media::detect_image_ext(&body).is_none()
                {
                    return Err(refuse(415, format!("the bytes are not a {media_type} image")));
                }
                let Some(intake) = self.media_intake.lock().unwrap().clone() else {
                    return Err(refuse(503, "no media store is wired on this server"));
                };
                let size = body.len();
                let opts = crate::ports::MediaSaveOptions {
                    filename_hint: Some(slot.to_string()),
                    source: Some(format!("module:{module}")),
                    ..Default::default()
                };
                // The media gate re-reads the bytes; a file that is not what its type claims is
                // refused there. A slot with a held place fills that place, so whatever already
                // shows its address turns from "being made" into the file.
                let held_slug = reserved
                    .as_ref()
                    .and_then(|p| p.get("slug"))
                    .and_then(Value::as_str)
                    .map(String::from);
                let saved = match held_slug {
                    Some(slug) => intake.fill(&slug, body, &media_type).await,
                    None => intake.intake(body, &media_type, opts).await,
                }
                .map_err(|e| refuse(415, format!("the media store refused the file: {e}")))?;
                let media = json!({
                    "url": saved.url,
                    "slug": saved.slug,
                    "bytes": size,
                    "contentType": media_type,
                });
                let mut rec = json!({ "sha256": digest, "media": media, "done": false, "at": now_secs() });
                if let Some(place) = &reserved {
                    rec["reserved"] = place.clone();
                }
                if let Err(e) = self.storage.write(&record_path, &rec.to_string()).await {
                    tracing::warn!(module, slot, error = %e, "[ModuleManager] upload record not written");
                }
                media
            }
        };

        let input = json!({ "action": decl.action, "slot": slot, "media": media });
        let outcome = self.run(module, &input).await;
        match outcome {
            Ok(out) if out.success => {
                let response = json!({ "success": true, "media": media, "result": out.data });
                let mut rec = json!({
                    "sha256": digest, "media": media, "done": true, "at": now_secs(), "response": response,
                });
                if let Some(place) = &reserved {
                    rec["reserved"] = place.clone();
                }
                if let Err(e) = self.storage.write(&record_path, &rec.to_string()).await {
                    tracing::warn!(module, slot, error = %e, "[ModuleManager] upload record not written");
                }
                Ok(response)
            }
            Ok(out) => Err(refuse(
                502,
                format!(
                    "the file is stored, but {module}.{} refused it: {} — send the same file again to retry",
                    decl.action,
                    out.error.or(out.error_key).unwrap_or_default()
                ),
            )),
            Err(e) => Err(refuse(
                502,
                format!(
                    "the file is stored, but {module}.{} did not run: {e} — send the same file again to retry",
                    decl.action
                ),
            )),
        }
    }

    /// Modules a presented `mcpAccess` key opens — every module whose declared secret holds
    /// exactly this value. Empty = not a module key.
    pub async fn mcp_key_modules(&self, presented: &str) -> Vec<String> {
        let presented = presented.trim();
        if presented.len() < MIN_KEY_LEN {
            return Vec::new();
        }
        let mut entries = self.list_system_modules().await;
        entries.extend(self.list_user_modules().await);
        let mut out: Vec<String> = Vec::new();
        for e in entries {
            let Some(cfg) = self.get_module_config(&e.scope, &e.name).await else { continue };
            let Some(secret) = parse_mcp_access_secret(&cfg) else { continue };
            let Some(stored) = self
                .vault
                .get_secret(&crate::vault_keys::vk_user_secret(&secret))
                .filter(|v| v.len() >= MIN_KEY_LEN)
            else {
                continue;
            };
            if same_secret(presented, &stored) && !out.contains(&e.name) {
                out.push(e.name);
            }
        }
        out
    }

    /// The output of a module's declared `publicStatus` action, reused for a few seconds.
    /// `Err(404)` = the module publishes no status; `Err(503)` = the action did not answer.
    pub async fn public_status(&self, module: &str) -> Result<Value, u16> {
        if !valid_slot(module) {
            return Err(404);
        }
        let Some(action) = self.module_config(module).await.as_ref().and_then(parse_public_status_action) else {
            return Err(404);
        };
        let mut cache = status_cache().lock().await;
        if let Some((at, answer)) = cache.get(module) {
            if at.elapsed() < PUBLIC_STATUS_REUSE {
                return answer.clone();
            }
        }
        let answer = match self.run_raw(module, &json!({ "action": action })).await {
            Ok(out) if out.success => Ok(out.data),
            Ok(out) => {
                tracing::warn!(module, error = ?out.error, "[ModuleManager] public status action failed");
                Err(503)
            }
            Err(e) => {
                tracing::warn!(module, error = %e, "[ModuleManager] public status action did not run");
                Err(503)
            }
        };
        cache.insert(module.to_string(), (Instant::now(), answer.clone()));
        answer
    }
}

/// What a core tool hands back when a module answered for it: the places it holds, in order.
/// No place = no answer — the file would have nowhere to show up.
pub(crate) fn capability_reply(tool: &str, module: &str, data: &Value) -> Result<Value, String> {
    let places: Vec<&Value> = match data.get("pendingMedia").and_then(Value::as_array) {
        Some(list) if !list.is_empty() => list.iter().collect(),
        _ => data.get("media").into_iter().collect(),
    };
    let urls: Vec<String> = places
        .iter()
        .filter_map(|p| p.get("url").and_then(Value::as_str).map(String::from))
        .collect();
    if urls.is_empty() {
        let why = data
            .get("pendingMediaError")
            .and_then(Value::as_str)
            .unwrap_or("it held no place for the file");
        return Err(format!("{module} answered without a file: {why}"));
    }
    Ok(json!({
        "slug": places[0].get("slug").cloned().unwrap_or(Value::Null),
        "url": urls[0],
        "urls": urls,
        "status": "rendering",
        "provider": module,
        "next": format!(
            "{module} is making it — do NOT call {tool} again for this request. Embed this exact url in an image block now; the UI shows a being-made card and swaps in the file when it arrives, which can take minutes."
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module answering for a core tool hands back its held places, in order — and an answer
    /// with no place is a failure, so the next provider gets the call.
    #[test]
    fn a_capability_answer_is_its_held_places() {
        let data = json!({"ids": ["a", "b"], "pendingMedia": [
            {"slot": "a", "url": "/user/media/a.png", "slug": "a", "contentType": "image/png"},
            {"slot": "b", "url": "/user/media/b.png", "slug": "b", "contentType": "image/png"}
        ]});
        let v = capability_reply("image_gen", "muse", &data).unwrap();
        assert_eq!(v["url"], "/user/media/a.png");
        assert_eq!(v["urls"], json!(["/user/media/a.png", "/user/media/b.png"]));
        assert_eq!(v["slug"], "a");
        assert_eq!(v["provider"], "muse");
        assert_eq!(v["status"], "rendering");
        assert!(v["next"].as_str().unwrap().contains("image_gen"));

        let one = capability_reply("image_gen", "m", &json!({"media": {"url": "/user/media/c.png", "slug": "c"}}));
        assert_eq!(one.unwrap()["urls"], json!(["/user/media/c.png"]));

        let none = capability_reply("image_gen", "m", &json!({"id": "x", "pendingMediaError": "no upload"}));
        assert!(none.unwrap_err().contains("no upload"));
        assert!(capability_reply("image_gen", "m", &json!({"id": "x"})).is_err());
    }

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn hmac_hashes_a_long_key_first_rfc4231_case_6() {
        let key = [0xaau8; 131];
        let mac = hmac_sha256(&key, b"Test Using Larger Than Block-Size Key - Hash Key First");
        assert_eq!(
            hex::encode(mac),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn slot_charset_is_closed() {
        assert!(valid_slot("r20261218153012a3f2"));
        assert!(valid_slot("a-b_C9"));
        assert!(!valid_slot(""));
        assert!(!valid_slot("../x"));
        assert!(!valid_slot("a/b"));
        assert!(!valid_slot("a b"));
        assert!(!valid_slot("한글"));
        assert!(!valid_slot(&"x".repeat(65)));
    }

    #[test]
    fn upload_declaration_reads_defaults_and_caps() {
        let d = parse_upload_decl(&json!({"upload": {"action": "uploaded"}})).unwrap();
        assert_eq!(d.max_bytes, UPLOAD_HARD_MAX_BYTES);
        assert!(d.types.is_empty());
        let d = parse_upload_decl(&json!({"upload": {
            "action": " uploaded ", "maxBytes": 10_u64 * UPLOAD_HARD_MAX_BYTES as u64,
            "types": ["Image/WebP", "", "video/mp4"]
        }}))
        .unwrap();
        assert_eq!(d.action, "uploaded");
        assert_eq!(d.max_bytes, UPLOAD_HARD_MAX_BYTES);
        assert_eq!(d.types, vec!["image/webp".to_string(), "video/mp4".to_string()]);
        assert!(parse_upload_decl(&json!({"upload": {"action": ""}})).is_none());
        assert!(parse_upload_decl(&json!({})).is_none());
    }

    #[test]
    fn access_and_status_declarations() {
        assert_eq!(
            parse_mcp_access_secret(&json!({"mcpAccess": {"secret": "MUSE_KEY"}})).as_deref(),
            Some("MUSE_KEY")
        );
        assert!(parse_mcp_access_secret(&json!({"mcpAccess": {"secret": " "}})).is_none());
        assert_eq!(
            parse_public_status_action(&json!({"publicStatus": {"action": "status"}})).as_deref(),
            Some("status")
        );
        assert!(parse_public_status_action(&json!({"publicStatus": {}})).is_none());
    }

    #[test]
    fn media_type_drops_parameters() {
        assert_eq!(media_type_of("Image/WebP; charset=binary"), "image/webp");
        assert_eq!(media_type_of(""), "");
    }
}
