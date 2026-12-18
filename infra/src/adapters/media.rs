//! LocalMediaAdapter — IMediaPort 의 로컬 파일 + JSON 메타 구현체.
//!
//! 옛 TS infra/media/local-adapter.ts Rust 재구현 (Phase B-15 minimum).
//!
//! 디렉토리 구조:
//!   <root>/user/media/<slug>.<ext>      — 원본 binary
//!   <root>/user/media/<slug>.meta.json  — MediaFileRecord JSON
//!   <root>/system/media/...
//!
//! Slug 네이밍: YYYY-MM-DD-<hint-slug>-<rand4>. 한국어 hint 허용 (UTF-8).
//! 날짜 = 설정 시간대의 달력(owner 우선, `system:timezone` 폴백) — UTC 호스트 시계가 아니다.
//!
//! Phase B-15+ 후속:
//! - saveVariant / updateMeta 의 variants 처리 — IImageProcessorPort 설정된 후
//! - finalizeBase (placeholder swap) — 비동기 image_gen 패턴

use chrono::Utc;
use rand::Rng;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use firebat_core::ports::{
    IMediaPort, IVaultPort, InfraResult, MediaFileRecord, MediaListOpts, MediaListResult,
    MediaSaveOptions, MediaSaveResult, MediaScope, MediaVariantMeta,
};
use firebat_core::utils::timezone::resolve_tz;

/// One sentence for "the record is not there", wherever the panel can reach it. The slug in the
/// old message named a thing that by definition does not exist, and the reader is a person
/// looking at a card, not someone who can act on a slug. Delete itself no longer reports this
/// at all — reaching absence is what it was asked to do.
const MEDIA_GONE: &str = "파일이 존재하지 않거나 이미 삭제되었습니다";

pub struct LocalMediaAdapter {
    root: PathBuf,
    /// Slug dates are a calendar concept, so they resolve in the configured zone — without this
    /// (unit tests) they fall back to UTC, which is the pre-wiring behavior.
    vault: Option<Arc<dyn IVaultPort>>,
}

impl LocalMediaAdapter {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            vault: None,
        }
    }

    pub fn with_vault(mut self, vault: Arc<dyn IVaultPort>) -> Self {
        self.vault = Some(vault);
        self
    }

    fn scope_dir(&self, scope: MediaScope) -> PathBuf {
        self.root.join(scope.as_str()).join("media")
    }

    /// hub_owner 영역 path 분기:
    /// - 빈 string / 형식 오류: 일반 scope_dir
    /// - `<instance_id>` (instance 단위): `user/hub/<id>/media/`
    /// - `<instance_id>:<session_id>` (visitor 별 격리): `user/hub/<id>/<sid>/media/`
    fn effective_dir(&self, scope: MediaScope, hub_owner: Option<&str>) -> PathBuf {
        let Some(raw) = hub_owner.filter(|s| !s.is_empty()) else {
            return self.scope_dir(scope);
        };
        let parts: Vec<&str> = raw.split(':').collect();
        for p in &parts {
            if !Self::is_safe_hub_id(p) { return self.scope_dir(scope); }
        }
        match parts.len() {
            1 => self.root.join("user").join("hub").join(parts[0]).join("media"),
            2 => self.root.join("user").join("hub").join(parts[0]).join(parts[1]).join("media"),
            _ => self.scope_dir(scope),
        }
    }

    /// hub_owner part path traversal 가드 — 영숫자 / 하이픈 / 언더스코어만 허용.
    fn is_safe_hub_id(id: &str) -> bool {
        !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    /// hub_owner 전체 형식 검증 — `<inst>` 또는 `<inst>:<sid>` (각 part 안전). effective_dir 과 동일 기준.
    /// 누수 root: list/save/find 가 콜론 포함 owner 를 is_safe_hub_id(whole-string)로 검증 → 거부 → admin 폴백.
    fn is_safe_hub_owner(owner: &str) -> bool {
        if owner.is_empty() { return false; }
        let parts: Vec<&str> = owner.split(':').collect();
        (parts.len() == 1 || parts.len() == 2) && parts.iter().all(|p| Self::is_safe_hub_id(p))
    }

    fn ext_from_content_type(content_type: &str) -> &'static str {
        match content_type.to_lowercase().as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/jpg" => "jpg",
            "image/webp" => "webp",
            "image/avif" => "avif",
            "image/gif" => "gif",
            "image/svg+xml" => "svg",
            // The media store is the ONE intake door for files a module consumes (the sing
            // track's scores, hums, coach recordings — and the office master decks later).
            // Audio and MIDI were falling through to ".bin", which stores fine and then loses
            // the one thing a player and a MIDI parser key on: what the file is.
            "audio/mpeg" | "audio/mp3" => "mp3",
            "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
            "audio/ogg" | "application/ogg" => "ogg",
            "audio/webm" => "webm",
            "audio/mp4" | "audio/x-m4a" | "audio/aac" => "m4a",
            "audio/flac" | "audio/x-flac" => "flac",
            "audio/midi" | "audio/x-midi" | "audio/mid" => "mid",
            // Video. A file that arrives with bytes gets its extension from them (the manager's
            // gate); a place held before the file exists has only this name to go by, and a
            // held video named .bin read in the chat as a document (2026-12-18, muse).
            "video/mp4" | "video/x-m4v" => "mp4",
            "video/webm" => "webm",
            "video/quicktime" => "mov",
            // Documents — the same intake door again (office decks, sheets, HWPX, PDF).
            // The manager's magic-byte gate has already verified the container by the time
            // save() reaches here; this map only keeps the stored name honest.
            "application/vnd.recordare.musicxml" => "mxl",
            "application/vnd.recordare.musicxml+xml" => "musicxml",
            // Karaoke lyric timing (sing's LRC lane) — text, but the extension is the contract
            // every player keys on, so it must not fall through to ".bin".
            "application/x-lrc" | "text/lrc" => "lrc",
            "application/pdf" => "pdf",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
            "application/vnd.hancom.hwpx" | "application/haansofthwpx" | "application/hwp+zip" => {
                "hwpx"
            }
            "application/zip" | "application/x-zip-compressed" => "zip",
            "text/markdown" => "md",
            "text/plain" => "txt",
            "text/csv" => "csv",
            _ => "bin",
        }
    }

    /// Content type (+ extension) → media kind.
    /// `image | audio | score | lyrics | document | other`, and `music` = audio ∪ score ∪ lyrics
    /// as a group the filter accepts. Music arrives in three forms and a person looking for a
    /// piece wants all three near each other: the sound, the notation that makes it, and the
    /// words that go over it. Before this, a `.mid` sat under audio (where it cannot even play)
    /// while its `.mxl` sat under "other" — the same piece in two tabs.
    ///
    /// The **extension decides for our own formats**, because the claimed type is not reliable
    /// for them: measured on the live store, one `.mxl` had arrived as `application/octet-stream`
    /// and `.mid` was split across `audio/mid` and `audio/midi`. The browser has no MIME for a
    /// score, so the byte gate is what vouches for these files, not the claim.
    fn media_kind_of(content_type: &str, ext: &str) -> &'static str {
        match ext.to_ascii_lowercase().as_str() {
            "mid" | "midi" | "mxl" | "musicxml" => return "score",
            "lrc" => return "lyrics",
            _ => {}
        }
        let ct = content_type.to_ascii_lowercase();
        if ct.starts_with("image/") {
            "image"
        } else if ct.starts_with("audio/") || ct == "application/ogg" {
            "audio"
        } else if ct.starts_with("video/") {
            "video"
        } else if matches!(
            ct.as_str(),
            "application/pdf"
                | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                | "application/vnd.hancom.hwpx"
                | "application/haansofthwpx"
                | "application/hwp+zip"
                | "application/zip"
                | "application/x-zip-compressed"
                | "text/markdown"
                | "text/plain"
                | "text/csv"
        ) {
            "document"
        } else {
            "other"
        }
    }

    /// Does a record belong under the chip the caller asked for? `music` and `image` are
    /// groups; the image sub-chips split by `source` — the record kind stays `image`, what
    /// differs is where the picture came from (generated / a module's declared clip-art /
    /// the rest, which is uploads and ordinary module output).
    fn kind_matches(record_kind: &str, source: Option<&str>, asked: &str) -> bool {
        match asked {
            "music" => matches!(record_kind, "audio" | "score" | "lyrics"),
            "generated" => record_kind == "image" && source == Some("ai-generated"),
            "clipart" => record_kind == "image" && source == Some("clipart"),
            "photo" => {
                record_kind == "image"
                    && !matches!(source, Some("ai-generated") | Some("clipart"))
            }
            _ => record_kind == asked,
        }
    }

    fn make_slug(&self, filename_hint: Option<&str>, hub_owner: Option<&str>) -> String {
        // The date is the OWNER's calendar day, not the host clock's — a file saved at 08:00 KST
        // must not carry yesterday's name. `hub:` prefix = the vault key shape hub-scoped
        // settings already use; admin/global falls through to `system:timezone`.
        let date = match &self.vault {
            Some(v) => {
                let owner = hub_owner.map(|h| format!("hub:{h}"));
                let tz = resolve_tz(v, owner.as_deref());
                Utc::now().with_timezone(&tz).format("%Y-%m-%d").to_string()
            }
            None => Utc::now().format("%Y-%m-%d").to_string(),
        };
        let mut rng = rand::thread_rng();
        let rand4: u32 = rng.gen_range(0..0xFFFF);
        let hint = filename_hint
            .map(|h| {
                let normalized: String = h
                    .chars()
                    .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                    .collect();
                if normalized.is_empty() {
                    String::new()
                } else {
                    let truncated: String = normalized.chars().take(40).collect();
                    truncated.to_lowercase()
                }
            })
            .unwrap_or_default();
        if hint.is_empty() {
            format!("{date}-{rand4:04x}")
        } else {
            format!("{date}-{hint}-{rand4:04x}")
        }
    }

    /// The derivative files this record declares as its own — the thumbnail and every
    /// variant — as bare filenames.
    ///
    /// A record only ever owns names that begin with its own slug, so the guard is a rule and
    /// not a suffix list: a malformed (or crafted) url cannot aim the unlink at a neighbour's
    /// file or out of the directory. `read_declared_variant` already serves from this same
    /// declaration — deleting from it keeps the two ends reading one source.
    fn declared_derivatives(slug: &str, record: &MediaFileRecord) -> Vec<String> {
        let prefix = format!("{slug}-");
        let mut names: Vec<String> = Vec::new();
        for url in record
            .thumbnail_url
            .iter()
            .map(String::as_str)
            .chain(record.variants.iter().map(|v| v.url.as_str()))
        {
            let Some(name) = url.rsplit('/').next() else {
                continue;
            };
            if !name.starts_with(&prefix) || name.contains("..") {
                continue;
            }
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
        names
    }

    /// The meta file IS the record's existence, so unlinking one that is already gone landed on
    /// the outcome we asked for. Every other error still surfaces.
    async fn unlink_meta(path: &Path) -> InfraResult<()> {
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("media meta 삭제 실패: {e}")),
        }
    }

    fn meta_path(&self, scope: MediaScope, slug: &str) -> PathBuf {
        self.scope_dir(scope).join(format!("{slug}.meta.json"))
    }

    fn binary_path(&self, scope: MediaScope, slug: &str, ext: &str) -> PathBuf {
        self.scope_dir(scope).join(format!("{slug}.{ext}"))
    }

    /// hub-aware meta path — hub_owner 있으면 hub dir, 없으면 일반 scope_dir.
    fn meta_path_hub(&self, scope: MediaScope, hub_owner: Option<&str>, slug: &str) -> PathBuf {
        self.effective_dir(scope, hub_owner).join(format!("{slug}.meta.json"))
    }

    fn binary_path_hub(&self, scope: MediaScope, hub_owner: Option<&str>, slug: &str, ext: &str) -> PathBuf {
        self.effective_dir(scope, hub_owner).join(format!("{slug}.{ext}"))
    }

    async fn write_meta(
        &self,
        scope: MediaScope,
        slug: &str,
        record: &MediaFileRecord,
    ) -> InfraResult<()> {
        let path = self.meta_path(scope, slug);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("media meta dir 생성 실패: {e}"))?;
        }
        let raw = serde_json::to_string_pretty(record)
            .map_err(|e| format!("meta 직렬화 실패: {e}"))?;
        tokio::fs::write(&path, raw)
            .await
            .map_err(|e| format!("meta write 실패: {e}"))?;
        Ok(())
    }

    async fn find_record(&self, slug: &str) -> Option<(MediaScope, MediaFileRecord)> {
        for scope in [MediaScope::User, MediaScope::System] {
            let path = self.meta_path(scope, slug);
            if let Ok(raw) = tokio::fs::read_to_string(&path).await {
                if let Ok(record) = serde_json::from_str::<MediaFileRecord>(&raw) {
                    return Some((scope, record));
                }
            }
        }
        None
    }

    /// variant 파일 read — `<slug>-<suffix>` stem 으로 온 요청을 그 base 레코드가 **선언한**
    /// variant URL 에서만 해석한다.
    ///
    /// 왜 필요한가: URL 핸들러는 파일명에서 확장자만 떼고 나머지를 slug 로 넘기는데, variant
    /// 파일명(`2026-07-27-ec08-thumb.webp`)은 레코드 slug 가 아니라 `find_record` 가 실패해
    /// **모든 variant(-thumb/-full/-480w/…)가 404** 였다(2026-07-27 실측 — 갤러리 미리보기가
    /// thumbnailUrl 을 쓰는데 그게 전부 깨졌다. variant 없는 이미지만 우연히 정상으로 보였다).
    ///
    /// 디렉토리를 뒤지거나 확장자를 추측하지 않고 레코드가 선언한 URL 목록에서만 찾는다 —
    /// 미선언 파일은 서빙되지 않고 경로 조립도 없다. content-type 은 그 variant 의 실제 포맷.
    async fn read_declared_variant(
        &self,
        stem: &str,
    ) -> Option<(Vec<u8>, String, MediaFileRecord)> {
        let base = stem.rsplit_once('-')?.0;
        let (scope, record) = self.find_record(base).await?;
        let declared = record
            .thumbnail_url
            .iter()
            .map(String::as_str)
            .chain(record.variants.iter().map(|v| v.url.as_str()));
        let filename = declared
            .filter_map(|url| url.rsplit('/').next())
            .find(|name| name.rsplit_once('.').map(|(s, _)| s == stem).unwrap_or(false))?
            .to_string();
        let binary = tokio::fs::read(self.scope_dir(scope).join(&filename))
            .await
            .ok()?;
        let content_type = match filename.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()) {
            Some(e) if e == "webp" => "image/webp",
            Some(e) if e == "avif" => "image/avif",
            Some(e) if e == "jpg" || e == "jpeg" => "image/jpeg",
            _ => "image/png",
        };
        Some((binary, content_type.to_string(), record))
    }

    /// hub 격리 find — 그 hub dir(`user/hub/<inst>[/<sid>]/media/`)만 검색. `stat_owned`/
    /// `remove_owned` 의 단일 소스. 형식 오류 hub_owner = None(deny) — admin 폴백 금지
    /// (옛 dead-code 판은 형식 오류 시 admin find 로 새던 cross-tenant 폴백이 있었음).
    /// slug 도 경로 세그먼트라 traversal 가드 — 미디어 slug 는 생성 규칙상 안전 charset.
    async fn find_record_owned(&self, slug: &str, hub_owner: &str) -> Option<MediaFileRecord> {
        if !Self::is_safe_hub_owner(hub_owner) || !Self::is_safe_media_slug(slug) {
            return None;
        }
        let path = self
            .effective_dir(MediaScope::User, Some(hub_owner))
            .join(format!("{slug}.meta.json"));
        let raw = tokio::fs::read_to_string(&path).await.ok()?;
        serde_json::from_str::<MediaFileRecord>(&raw).ok()
    }

    /// slug 경로 세그먼트 가드 — 영숫자 / 하이픈 / 언더스코어 / 점(확장자 아님, id 안 점) 허용,
    /// 경로 구분자·`..` 거부.
    fn is_safe_media_slug(slug: &str) -> bool {
        !slug.is_empty()
            && !slug.contains("..")
            && slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    }

    fn url_for(scope: MediaScope, slug: &str, ext: &str) -> String {
        format!("/{}/media/{}.{}", scope.as_str(), slug, ext)
    }

    fn url_for_hub(hub_owner: &str, slug: &str, ext: &str) -> String {
        // hub_owner = `<inst>` 또는 `<inst>:<sid>`. URL 에서는 `/` 로 분리.
        let path_part = hub_owner.replace(':', "/");
        format!("/user/hub/{}/media/{}.{}", path_part, slug, ext)
    }
}

#[async_trait::async_trait]
impl IMediaPort for LocalMediaAdapter {
    async fn save(
        &self,
        binary: &[u8],
        content_type: &str,
        opts: &MediaSaveOptions,
    ) -> InfraResult<MediaSaveResult> {
        let scope = opts.scope.unwrap_or(MediaScope::User);
        let hub_owner = opts.hub_owner.as_deref().filter(|s| !s.is_empty());
        if let Some(id) = hub_owner {
            if !Self::is_safe_hub_owner(id) {
                return Err("media hub_owner: 잘못된 형식".to_string());
            }
        }
        let ext = opts
            .ext
            .clone()
            .unwrap_or_else(|| Self::ext_from_content_type(content_type).to_string());
        let slug = self.make_slug(opts.filename_hint.as_deref(), hub_owner);

        let bin_path = self.binary_path_hub(scope, hub_owner, &slug, &ext);
        if let Some(parent) = bin_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("media dir 생성 실패: {e}"))?;
        }
        tokio::fs::write(&bin_path, binary)
            .await
            .map_err(|e| format!("media binary write 실패: {e}"))?;

        let record = MediaFileRecord {
            slug: slug.clone(),
            ext: ext.clone(),
            content_type: content_type.to_string(),
            bytes: binary.len() as i64,
            width: None,
            height: None,
            created_at: Utc::now().timestamp_millis(),
            scope: Some(scope),
            filename_hint: opts.filename_hint.clone(),
            prompt: opts.prompt.clone(),
            revised_prompt: opts.revised_prompt.clone(),
            model: opts.model.clone(),
            size: opts.size.clone(),
            quality: opts.quality.clone(),
            aspect_ratio: opts.aspect_ratio.clone(),
            reference_image: opts.reference_image.clone(),
            variants: Vec::new(),
            thumbnail_url: None,
            blurhash: None,
            status: Some("done".to_string()),
            error_msg: None,
            source: opts.source.clone().or_else(|| Some("ai-generated".to_string())),
            hub_owner: hub_owner.map(String::from),
            wait_until: None,
        };
        // hub-aware meta write
        let meta_path = self.meta_path_hub(scope, hub_owner, &slug);
        if let Some(parent) = meta_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("meta dir 생성 실패: {e}"))?;
        }
        let raw = serde_json::to_vec_pretty(&record).map_err(|e| format!("meta 직렬화 실패: {e}"))?;
        tokio::fs::write(&meta_path, raw)
            .await
            .map_err(|e| format!("meta write 실패: {e}"))?;

        let url = match hub_owner {
            Some(id) => Self::url_for_hub(id, &slug, &ext),
            None => Self::url_for(scope, &slug, &ext),
        };
        Ok(MediaSaveResult {
            slug: slug.clone(),
            url,
            thumbnail_url: None,
            variants: Vec::new(),
            blurhash: None,
            width: None,
            height: None,
            bytes: binary.len() as i64,
        })
    }

    async fn save_error_record(
        &self,
        opts: &MediaSaveOptions,
        error_msg: &str,
    ) -> InfraResult<String> {
        let scope = opts.scope.unwrap_or(MediaScope::User);
        let slug = self.make_slug(
            opts.filename_hint.as_deref(),
            opts.hub_owner.as_deref().filter(|s| !s.is_empty()),
        );
        let record = MediaFileRecord {
            slug: slug.clone(),
            ext: "png".to_string(),
            content_type: "image/png".to_string(),
            bytes: 0,
            width: None,
            height: None,
            created_at: Utc::now().timestamp_millis(),
            scope: Some(scope),
            filename_hint: opts.filename_hint.clone(),
            prompt: opts.prompt.clone(),
            revised_prompt: opts.revised_prompt.clone(),
            model: opts.model.clone(),
            size: opts.size.clone(),
            quality: opts.quality.clone(),
            aspect_ratio: opts.aspect_ratio.clone(),
            reference_image: opts.reference_image.clone(),
            variants: Vec::new(),
            thumbnail_url: None,
            blurhash: None,
            status: Some("error".to_string()),
            error_msg: Some(error_msg.to_string()),
            source: opts.source.clone().or_else(|| Some("ai-generated".to_string())),
            hub_owner: opts.hub_owner.clone(),
            wait_until: None,
        };
        self.write_meta(scope, &slug, &record).await?;
        Ok(slug)
    }

    async fn reserve(
        &self,
        opts: &MediaSaveOptions,
        content_type: &str,
        wait_until: i64,
    ) -> InfraResult<MediaSaveResult> {
        // Admin scope only: a place is held for a module's product, never a hub visitor's.
        if opts.hub_owner.as_deref().is_some_and(|s| !s.is_empty()) {
            return Err("a held place is admin-scope only".to_string());
        }
        let scope = opts.scope.unwrap_or(MediaScope::User);
        let ext = opts
            .ext
            .clone()
            .unwrap_or_else(|| Self::ext_from_content_type(content_type).to_string());
        let slug = self.make_slug(opts.filename_hint.as_deref(), None);
        let record = MediaFileRecord {
            slug: slug.clone(),
            ext: ext.clone(),
            content_type: content_type.to_string(),
            bytes: 0,
            width: None,
            height: None,
            created_at: Utc::now().timestamp_millis(),
            scope: Some(scope),
            filename_hint: opts.filename_hint.clone(),
            prompt: opts.prompt.clone(),
            revised_prompt: None,
            model: opts.model.clone(),
            size: opts.size.clone(),
            quality: opts.quality.clone(),
            aspect_ratio: opts.aspect_ratio.clone(),
            reference_image: opts.reference_image.clone(),
            variants: Vec::new(),
            thumbnail_url: None,
            blurhash: None,
            status: Some("rendering".to_string()),
            error_msg: None,
            source: opts.source.clone(),
            hub_owner: None,
            wait_until: Some(wait_until),
        };
        self.write_meta(scope, &slug, &record).await?;
        Ok(MediaSaveResult {
            slug: slug.clone(),
            url: Self::url_for(scope, &slug, &ext),
            thumbnail_url: None,
            variants: Vec::new(),
            blurhash: None,
            width: None,
            height: None,
            bytes: 0,
        })
    }

    async fn read(
        &self,
        slug: &str,
    ) -> InfraResult<Option<(Vec<u8>, String, MediaFileRecord)>> {
        // read 는 hub_owner 인자 없음 — admin scope 우선 + 매 hub dir 스캔 X (URL handler 가
        // hub-scoped URL 영역 별도 처리해야). 본 메서드는 admin only path.
        let Some((scope, record)) = self.find_record(slug).await else {
            // 레코드가 없으면 variant stem(`<slug>-thumb` 등)일 수 있다 — 선언된 것만 해석.
            return Ok(self.read_declared_variant(slug).await);
        };
        let bin_path = self.binary_path(scope, slug, &record.ext);
        let binary = match tokio::fs::read(&bin_path).await {
            Ok(b) => b,
            Err(_) if record.status.as_deref() == Some("error") => Vec::new(),
            Err(e) => return Err(format!("media binary read 실패: {e}")),
        };
        let content_type = record.content_type.clone();
        Ok(Some((binary, content_type, record)))
    }

    async fn stat(&self, slug: &str) -> InfraResult<Option<MediaFileRecord>> {
        Ok(self.find_record(slug).await.map(|(_, r)| r))
    }

    /// Deleting is idempotent — absence is the state the caller asked for, so arriving at it
    /// twice is not a failure.
    ///
    /// The panel double-fires when the box is slow, and the second call used to land in one of
    /// two windows: after the first finished (no record → "미존재") or between the lookup and
    /// the meta unlink (ENOENT → "media meta 삭제 실패"). Two sentences for one delete that had
    /// already succeeded, and neither was a success, so the card stayed and the user clicked
    /// again. Both windows close here.
    async fn remove(&self, slug: &str) -> InfraResult<()> {
        let Some((scope, record)) = self.find_record(slug).await else {
            return Ok(());
        };
        let dir = self.scope_dir(scope);
        let _ = tokio::fs::remove_file(dir.join(format!("{slug}.{}", record.ext))).await;
        for name in Self::declared_derivatives(slug, &record) {
            let _ = tokio::fs::remove_file(dir.join(name)).await;
        }
        Self::unlink_meta(&self.meta_path(scope, slug)).await
    }

    async fn stat_owned(&self, slug: &str, hub_owner: &str) -> InfraResult<Option<MediaFileRecord>> {
        Ok(self.find_record_owned(slug, hub_owner).await)
    }

    async fn remove_owned(&self, slug: &str, hub_owner: &str) -> InfraResult<()> {
        let Some(record) = self.find_record_owned(slug, hub_owner).await else {
            // 미소유·미존재 동일 메시지 — 타 hub 미디어 존재 여부 비노출 (manager 기존 문구 유지).
            return Err("이 자료에 접근할 권한이 없습니다.".to_string());
        };
        let dir = self.effective_dir(MediaScope::User, Some(hub_owner));
        let _ = tokio::fs::remove_file(dir.join(format!("{slug}.{}", record.ext))).await;
        for name in Self::declared_derivatives(slug, &record) {
            let _ = tokio::fs::remove_file(dir.join(name)).await;
        }
        Self::unlink_meta(&dir.join(format!("{slug}.meta.json"))).await
    }

    async fn list(&self, opts: &MediaListOpts) -> InfraResult<MediaListResult> {
        // hub_owner 있으면 `user/hub/<id>/media/` 만 스캔. 없으면 admin scope (user/system).
        // hub_owner 가 있으면(콜론 포함 inst:sess 도) 그 hub dir 만 스캔. 형식 틀린 non-empty owner = deny(빈 결과,
        // admin 폴백 금지) — 옛 is_safe_hub_id(whole-string)가 콜론 거부→admin 스캔하던 cross-tenant 누수 root fix.
        let hub_owner = opts.hub_owner.as_deref().filter(|s| !s.is_empty());
        let dirs: Vec<PathBuf> = match hub_owner {
            Some(id) if Self::is_safe_hub_owner(id) => vec![self.effective_dir(MediaScope::User, Some(id))],
            Some(_) => Vec::new(), // 형식 오류 hub_owner — admin 폴백 대신 빈 결과(deny)
            None => {
                let scopes: Vec<MediaScope> = match opts.scope {
                    Some(s) => vec![s],
                    None => vec![MediaScope::User, MediaScope::System],
                };
                scopes.into_iter().map(|s| self.scope_dir(s)).collect()
            }
        };
        let mut all: Vec<MediaFileRecord> = Vec::new();
        for dir in dirs {
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(e) => e,
                Err(_) => continue,
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if !name_str.ends_with(".meta.json") {
                    continue;
                }
                let path = entry.path();
                if let Ok(raw) = tokio::fs::read_to_string(&path).await {
                    if let Ok(record) = serde_json::from_str::<MediaFileRecord>(&raw) {
                        all.push(record);
                    }
                }
            }
        }
        // 검색 필터
        if let Some(q) = opts.search.as_deref() {
            if !q.trim().is_empty() {
                let qlow = q.to_lowercase();
                all.retain(|r| {
                    let matches_field = |field: &Option<String>| {
                        field
                            .as_deref()
                            .map(|s| s.to_lowercase().contains(&qlow))
                            .unwrap_or(false)
                    };
                    r.slug.to_lowercase().contains(&qlow)
                        || matches_field(&r.filename_hint)
                        || matches_field(&r.prompt)
                        || matches_field(&r.model)
                });
            }
        }
        // 종류 필터 — content_type 분류. 페이지네이션 앞에서 걸러야 offset/total 이 맞는다.
        if let Some(kind) = opts.kind.as_deref().filter(|k| !k.is_empty() && *k != "all") {
            all.retain(|r| {
                Self::kind_matches(
                    Self::media_kind_of(&r.content_type, &r.ext),
                    r.source.as_deref(),
                    kind,
                )
            });
        }
        // 정렬 — 기본 최신순. name 은 표시 이름(filenameHint 우선) 기준, size 는 큰 것부터.
        match opts.sort.as_deref().unwrap_or("newest") {
            "oldest" => all.sort_by(|a, b| a.created_at.cmp(&b.created_at)),
            "name" => all.sort_by(|a, b| {
                let an = a.filename_hint.as_deref().unwrap_or(&a.slug).to_lowercase();
                let bn = b.filename_hint.as_deref().unwrap_or(&b.slug).to_lowercase();
                an.cmp(&bn)
            }),
            "size" => all.sort_by(|a, b| b.bytes.cmp(&a.bytes)),
            _ => all.sort_by(|a, b| b.created_at.cmp(&a.created_at)),
        }
        let total = all.len();
        let offset = opts.offset.unwrap_or(0);
        let limit = opts.limit.unwrap_or(50).min(500);
        let items: Vec<MediaFileRecord> = all.into_iter().skip(offset).take(limit).collect();
        Ok(MediaListResult { items, total })
    }

    async fn update_meta(&self, slug: &str, patch: &serde_json::Value) -> InfraResult<()> {
        let Some((scope, record)) = self.find_record(slug).await else {
            return Err(MEDIA_GONE.to_string());
        };
        // record JSON 으로 변환 → patch 머지 → 다시 record (typed serde 보존)
        let mut record_value = serde_json::to_value(&record)
            .map_err(|e| format!("record 직렬화: {e}"))?;
        if let (serde_json::Value::Object(rmap), serde_json::Value::Object(pmap)) =
            (&mut record_value, patch)
        {
            for (k, v) in pmap {
                rmap.insert(k.clone(), v.clone());
            }
        }
        let updated: MediaFileRecord = serde_json::from_value(record_value)
            .map_err(|e| format!("patched record 역직렬화: {e}"))?;
        self.write_meta(scope, slug, &updated).await?;
        Ok(())
    }

    async fn finalize_base(
        &self,
        slug: &str,
        scope: &str,
        binary: &[u8],
        content_type: &str,
        ext_override: Option<&str>,
    ) -> InfraResult<()> {
        let scope_enum = MediaScope::from_str_or_user(scope);
        let new_ext = ext_override
            .map(String::from)
            .unwrap_or_else(|| Self::ext_from_content_type(content_type).to_string());

        // 기존 record 로드 — meta 설정되어 있어야 finalize 가능 (placeholder 가 설정한 상태)
        let Some((found_scope, mut record)) = self.find_record(slug).await else {
            return Err(format!("finalize_base: {MEDIA_GONE}"));
        };
        if found_scope != scope_enum {
            return Err(format!(
                "finalize_base: scope mismatch (요청 {} / 실제 {})",
                scope_enum.as_str(),
                found_scope.as_str()
            ));
        }

        // 옛 ext 가 다르면 옛 파일 삭제 (PNG → WebP 변환 등)
        if record.ext != new_ext {
            let old_path = self.binary_path(scope_enum, slug, &record.ext);
            let _ = tokio::fs::remove_file(&old_path).await;
        }

        // 새 binary 저장
        let new_path = self.binary_path(scope_enum, slug, &new_ext);
        if let Some(parent) = new_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("finalize_base dir 생성: {e}"))?;
        }
        tokio::fs::write(&new_path, binary)
            .await
            .map_err(|e| format!("finalize_base binary write: {e}"))?;

        // 메타 갱신 — ext / contentType / bytes (status / width / height 는 caller 의 update_meta 로)
        record.ext = new_ext;
        record.content_type = content_type.to_string();
        record.bytes = binary.len() as i64;
        self.write_meta(scope_enum, slug, &record).await?;
        Ok(())
    }

    async fn save_variant(
        &self,
        slug: &str,
        scope: &str,
        suffix: &str,
        format: &str,
        binary: &[u8],
        _variant_meta: &MediaVariantMeta,
    ) -> InfraResult<String> {
        let scope_enum = MediaScope::from_str_or_user(scope);
        // 파일명 패턴: `<slug>-<suffix>.<format>` — 옛 TS 1:1.
        // suffix 예: `'480w'` / `'thumb'` / `'full'` (도메인 결정).
        let filename = format!("{}-{}.{}", slug, suffix, format);
        let path = self.scope_dir(scope_enum).join(&filename);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("variant dir 생성: {e}"))?;
        }
        tokio::fs::write(&path, binary)
            .await
            .map_err(|e| format!("variant binary write: {e}"))?;
        // URL 반환 — `/{scope}/media/<slug>-<suffix>.<format>` (옛 TS 1:1)
        Ok(format!("/{}/media/{}", scope_enum.as_str(), filename))
    }

    /// 채팅 첨부 이미지 임시 저장 — sharp 0, raw. 별도 디렉토리 `<root>/user/attachments/`.
    /// 갤러리와 분리 — 30일 후 cleanup_old_attachments 가 자동 삭제.
    async fn save_temp_attachment(&self, binary: &[u8], ext: &str) -> InfraResult<String> {
        let slug = self.make_slug(None, None);
        let attachments_dir = self.root.join("user").join("attachments");
        tokio::fs::create_dir_all(&attachments_dir)
            .await
            .map_err(|e| format!("attachments dir 생성: {e}"))?;
        let filename = format!("{slug}.{ext}");
        let path = attachments_dir.join(&filename);
        tokio::fs::write(&path, binary)
            .await
            .map_err(|e| format!("attachment write: {e}"))?;
        Ok(format!("/user/attachments/{filename}"))
    }

    /// 채팅 첨부 read — `/user/attachments/<filename>` URL handler 가 호출.
    /// path traversal 가드 + ext 기반 content-type 추론.
    async fn read_temp_attachment(
        &self,
        filename: &str,
    ) -> InfraResult<Option<(Vec<u8>, String)>> {
        // path traversal 가드 — slug 영역 영숫자/하이픈/언더스코어/점 만 허용 (Rust make_slug 산출 패턴).
        if filename.is_empty()
            || filename.contains('/')
            || filename.contains('\\')
            || filename.contains("..")
        {
            return Ok(None);
        }
        let path = self.root.join("user").join("attachments").join(filename);
        let binary = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("attachment read: {e}")),
        };
        // 확장자 기반 content-type — save_temp_attachment 가 detect_image_ext 결과 ext 만 사용 (jpg/png/webp/gif).
        let ext = filename.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        let content_type = match ext.to_lowercase().as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "webp" => "image/webp",
            "gif" => "image/gif",
            _ => "application/octet-stream",
        };
        Ok(Some((binary, content_type.to_string())))
    }

    /// 30일 retention cleanup — `cutoff_ms` 보다 mtime 이 오래된 파일 일괄 삭제.
    /// 응답: 삭제된 파일 개수.
    async fn cleanup_old_attachments(&self, cutoff_ms: i64) -> InfraResult<i64> {
        let attachments_dir = self.root.join("user").join("attachments");
        if !attachments_dir.exists() {
            return Ok(0);
        }
        let mut removed = 0i64;
        let mut entries = tokio::fs::read_dir(&attachments_dir)
            .await
            .map_err(|e| format!("attachments read_dir: {e}"))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| format!("attachments read_dir entry: {e}"))?
        {
            let path = entry.path();
            let Ok(meta) = entry.metadata().await else { continue };
            if !meta.is_file() {
                continue;
            }
            let Ok(mtime) = meta.modified() else { continue };
            let Ok(elapsed) = mtime.elapsed() else { continue };
            let mtime_ms = chrono::Utc::now().timestamp_millis()
                - (elapsed.as_millis() as i64);
            if mtime_ms < cutoff_ms {
                if tokio::fs::remove_file(&path).await.is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// conv-scoped 첨부 저장 — `<root>/user/attachments/<conv>/<name>`. 채팅에 붙은 미디어(TTS 오디오·
    /// 업로드 이미지)는 대화와 함께 살고, 대화 영구삭제 시 delete_conv_attachments 로 cascade 삭제된다.
    /// 30일 cleanup 대상 아님 — cleanup_old_attachments 의 is_file 가드가 conv 서브디렉토리를 건너뜀
    /// (= 대화 수명 따름). name = 호출자 지정 파일명(TTS = 캐시키 hash+provider+voice + ext).
    async fn save_conv_attachment(
        &self,
        conv: &str,
        name: &str,
        binary: &[u8],
    ) -> InfraResult<String> {
        let conv = sanitize_path_seg(conv);
        let name = sanitize_path_seg(name);
        if conv.is_empty() || name.is_empty() {
            return Err("conv/name path segment 무효".to_string());
        }
        let dir = self.root.join("user").join("attachments").join(&conv);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("conv attachment dir 생성: {e}"))?;
        tokio::fs::write(dir.join(&name), binary)
            .await
            .map_err(|e| format!("conv attachment write: {e}"))?;
        Ok(format!("/user/attachments/{conv}/{name}"))
    }

    /// conv-scoped 첨부 존재 시 URL (캐시 히트 확인 — 없으면 None). TTS 재생성 방지용.
    async fn conv_attachment_url(&self, conv: &str, name: &str) -> InfraResult<Option<String>> {
        let conv = sanitize_path_seg(conv);
        let name = sanitize_path_seg(name);
        if conv.is_empty() || name.is_empty() {
            return Ok(None);
        }
        let path = self
            .root
            .join("user")
            .join("attachments")
            .join(&conv)
            .join(&name);
        Ok(if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            Some(format!("/user/attachments/{conv}/{name}"))
        } else {
            None
        })
    }

    /// conv-scoped 첨부 read — `/user/attachments/<conv>/<name>` serve handler 가 호출.
    async fn read_conv_attachment(
        &self,
        conv: &str,
        name: &str,
    ) -> InfraResult<Option<(Vec<u8>, String)>> {
        let conv = sanitize_path_seg(conv);
        let name = sanitize_path_seg(name);
        if conv.is_empty() || name.is_empty() {
            return Ok(None);
        }
        let path = self
            .root
            .join("user")
            .join("attachments")
            .join(&conv)
            .join(&name);
        let binary = match tokio::fs::read(&path).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("conv attachment read: {e}")),
        };
        let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        Ok(Some((binary, attachment_content_type(ext))))
    }

    /// 대화 영구삭제 cascade — 그 대화의 첨부 디렉토리 통째 삭제(없으면 no-op).
    async fn delete_conv_attachments(&self, conv: &str) -> InfraResult<()> {
        let conv = sanitize_path_seg(conv);
        if conv.is_empty() {
            return Ok(());
        }
        let dir = self.root.join("user").join("attachments").join(&conv);
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("conv attachments 삭제: {e}")),
        }
    }
}

/// path segment 안전화 — traversal/구분자 방어. [a-zA-Z0-9._-] 만 남기고 나머지는 '_'.
/// 순수 `.`/`..` 또는 빈 결과는 무효(빈 문자열) 처리해 부모 디렉토리 탈출 차단.
fn sanitize_path_seg(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out == "." || out == ".." {
        String::new()
    } else {
        out
    }
}

/// 확장자 → content-type (이미지 + 오디오). conv 첨부 serve 용.
fn attachment_content_type(ext: &str) -> String {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" | "aac" => "audio/mp4",
        _ => "application/octet-stream",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn adapter() -> (LocalMediaAdapter, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let a = LocalMediaAdapter::new(dir.path());
        (a, dir)
    }

    /// A held place has no bytes yet, so its extension is the declared type's name for itself.
    #[tokio::test]
    async fn a_held_video_place_is_named_for_video() {
        let (a, _dir) = adapter();
        for (ct, ext) in [("video/mp4", "mp4"), ("video/webm", "webm"), ("image/png", "png")] {
            let held = a.reserve(&MediaSaveOptions::default(), ct, 0).await.unwrap();
            assert!(held.url.ends_with(&format!(".{ext}")), "{ct} -> {}", held.url);
        }
    }

    #[tokio::test]
    async fn save_then_read_roundtrip() {
        let (a, _dir) = adapter();
        let result = a
            .save(
                b"hello bytes",
                "image/png",
                &MediaSaveOptions {
                    filename_hint: Some("test".to_string()),
                    prompt: Some("a cat".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(result.url.starts_with("/user/media/"));
        assert_eq!(result.bytes, 11);

        let read = a.read(&result.slug).await.unwrap().unwrap();
        assert_eq!(read.0, b"hello bytes");
        assert_eq!(read.1, "image/png");
        assert_eq!(read.2.prompt.as_deref(), Some("a cat"));
    }

    /// variant 파일명(`<slug>-<suffix>.<fmt>`)으로 온 read 가 서빙돼야 한다.
    /// 회귀 대상 = 갤러리 미리보기 전멸(thumbnailUrl 404, 2026-07-27 실측).
    #[tokio::test]
    async fn read_serves_declared_variant_by_filename_stem() {
        let (a, _dir) = adapter();
        let saved = a
            .save(b"base png", "image/png", &MediaSaveOptions::default())
            .await
            .unwrap();
        let meta = MediaVariantMeta {
            width: 256,
            height: None,
            format: "webp".to_string(),
            bytes: 9,
        };
        a.save_variant(&saved.slug, "user", "thumb", "webp", b"thumb-bin", &meta)
            .await
            .unwrap();
        // 갤러리가 thumbnailUrl 을 쓰려면 레코드에 선언돼 있어야 한다.
        a.update_meta(
            &saved.slug,
            &serde_json::json!({
                "thumbnailUrl": format!("/user/media/{}-thumb.webp", saved.slug)
            }),
        )
        .await
        .unwrap();

        // URL 핸들러가 넘기는 형태 = 확장자 뗀 stem
        let stem = format!("{}-thumb", saved.slug);
        let read = a.read(&stem).await.unwrap().expect("variant 가 서빙돼야 함");
        assert_eq!(read.0, b"thumb-bin");
        assert_eq!(read.1, "image/webp", "variant 자기 포맷이어야 함(base png 아님)");
        assert_eq!(read.2.slug, saved.slug, "base 레코드를 돌려줘야 scope 검증이 산다");

        // 선언 안 된 stem 은 서빙 금지 — 파일이 있어도(경로 조립 방지)
        a.save_variant(&saved.slug, "user", "secret", "webp", b"x", &meta)
            .await
            .unwrap();
        let undeclared = format!("{}-secret", saved.slug);
        assert!(a.read(&undeclared).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn save_error_record_no_binary() {
        let (a, _dir) = adapter();
        let slug = a
            .save_error_record(
                &MediaSaveOptions {
                    prompt: Some("failed prompt".to_string()),
                    ..Default::default()
                },
                "OpenAI API timeout",
            )
            .await
            .unwrap();
        let stat = a.stat(&slug).await.unwrap().unwrap();
        assert_eq!(stat.status.as_deref(), Some("error"));
        assert_eq!(stat.error_msg.as_deref(), Some("OpenAI API timeout"));
        assert_eq!(stat.bytes, 0);
    }

    #[tokio::test]
    async fn list_with_search() {
        let (a, _dir) = adapter();
        a.save(
            b"a",
            "image/png",
            &MediaSaveOptions {
                prompt: Some("cat photo".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        a.save(
            b"b",
            "image/png",
            &MediaSaveOptions {
                prompt: Some("dog photo".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let result = a
            .list(&MediaListOpts {
                search: Some("cat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].prompt.as_deref(), Some("cat photo"));
    }

    #[tokio::test]
    async fn remove_drops_binary_and_meta() {
        let (a, _dir) = adapter();
        let r = a
            .save(b"x", "image/png", &MediaSaveOptions::default())
            .await
            .unwrap();
        assert!(a.stat(&r.slug).await.unwrap().is_some());
        a.remove(&r.slug).await.unwrap();
        assert!(a.stat(&r.slug).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn update_meta_merges_fields() {
        let (a, _dir) = adapter();
        let r = a
            .save(b"x", "image/png", &MediaSaveOptions::default())
            .await
            .unwrap();
        a.update_meta(
            &r.slug,
            &serde_json::json!({"width": 1024, "height": 768, "blurhash": "abc"}),
        )
        .await
        .unwrap();
        let stat = a.stat(&r.slug).await.unwrap().unwrap();
        assert_eq!(stat.width, Some(1024));
        assert_eq!(stat.height, Some(768));
        assert_eq!(stat.blurhash.as_deref(), Some("abc"));
    }

    #[tokio::test]
    async fn list_empty_returns_zero() {
        let (a, _dir) = adapter();
        let result = a.list(&MediaListOpts::default()).await.unwrap();
        assert_eq!(result.items.len(), 0);
        assert_eq!(result.total, 0);
    }
}
