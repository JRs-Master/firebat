//! MediaManager — 미디어 도메인 단일 매니저.
//!
//! 옛 TS `core/managers/media-manager.ts` 1:1 port. Phase B-18 Step 2d 설정.
//!
//! 책임:
//!   1) 이미지 생성 오케스트레이션 + 후처리 파이프라인 (resolve reference + imageGen.generate +
//!      aspectRatio crop + variants/blurhash/thumbnail/메타 업데이트)
//!   2) 미디어 CRUD (read/list/remove/stat) — IMediaPort thin wrapper
//!   3) 미디어 재생성 (regenerate_image_by_slug) — 기존 메타에서 prompt/model/aspectRatio 그대로
//!   4) 외부 노출 안전성 (is_media_ready) — og:image 등 SNS 캐싱 보호
//!   5) 이미지 모델·기본 size/quality 설정 (Vault `system:image-model` 등)
//!   6) SEO 이미지 후처리 설정 (variants, blurhash, thumbnail 등)
//!
//! 향후 확장: 동영상 (generate_video), 오디오 등도 같은 매니저에서 — generate_image 와 일관 인터페이스.
//!
//! BIBLE 준수:
//!   - SSE 발행 X (Core facade 의 책임 — generate_image / regenerate_image / remove_media 결과로 emit)
//!   - 매니저 간 직접 호출 X — Core 가 status_mgr 와 연결

use std::sync::Arc;
use std::time::SystemTime;

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::managers::cost::CostManager;
use crate::managers::event::EventManager;
use crate::managers::status::StatusManager;
use crate::ports::{
    FitMode, IImageGenPort, IImageProcessorPort, ILogPort, IMediaPort, IVaultPort, ImageFormat,
    ImageGenCallOpts, ImageGenOpts, ImageGenResult, ImageModelInfo, ImageReferenceImage, InfraResult,
    MediaFileRecord, MediaListOpts, MediaListResult, MediaSaveOptions, MediaSaveResult,
    MediaScope, MediaVariant, MediaVariantMeta, ResizeOpts,
};
use crate::vault_keys::{vk_module_settings, VK_IMAGE_MODEL, VK_IMAGE_QUALITY, VK_IMAGE_SIZE};

// ── SeoImageSettings (옛 TS DEFAULT_IMAGE_SETTINGS 1:1) ────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeoImageSettings {
    pub webp: bool,
    pub avif: bool,
    pub thumbnail: bool,
    pub variants: Vec<i64>,
    pub blurhash: bool,
    pub strip_exif: bool,
    pub progressive: bool,
    pub default_quality: u8,
    pub keep_original: bool,
}

impl Default for SeoImageSettings {
    fn default() -> Self {
        Self {
            webp: true,
            avif: true,
            thumbnail: true,
            variants: vec![480, 768, 1024],
            blurhash: true,
            strip_exif: true,
            progressive: true,
            default_quality: 85,
            keep_original: true,
        }
    }
}

// ── GenerateImageInput / Result (옛 TS 1:1) ────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateImageInput {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(rename = "filenameHint", default, skip_serializing_if = "Option::is_none")]
    pub filename_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MediaScope>,
    #[serde(rename = "aspectRatio", default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    /// AI 가 hub_context 가 있을 때 자동 주입 — 생성 결과 `user/hub/<id>/media/` 에 저장.
    #[serde(rename = "hubOwner", default, skip_serializing_if = "Option::is_none")]
    pub hub_owner: Option<String>,
    /// `"attention" | "entropy" | "center"` 또는 `{"x": 0.5, "y": 0.5}` (옛 TS 1:1).
    /// 직렬화 일반화: focus_point 는 string 또는 object — Value 그대로 보존.
    #[serde(rename = "focusPoint", default, skip_serializing_if = "Option::is_none")]
    pub focus_point: Option<serde_json::Value>,
    #[serde(rename = "referenceImage", default, skip_serializing_if = "Option::is_none")]
    pub reference_image: Option<ReferenceImageInput>,
    /// How many pictures this one request should produce (1..8, default 1).
    ///
    /// Several in one call, not one call several times: the parts of an animation
    /// cycle are drawn in the same context and so look like each other, which four
    /// separate calls cannot promise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

/// 외부에서 만들어진 이미지 바이너리의 미디어 편입 — `MediaManager` 구현.
///
/// AiManager(오케스트레이터)가 MediaManager(생성 오케스트레이터)를 통째로 잡지 않도록 끼우는
/// 좁은 포트. 매니저가 코어 포트를 구현해 manager→manager 결합을 끊는 `IMemoryFacadePort` 선례.
#[async_trait::async_trait]
pub trait IImageImportPort: Send + Sync {
    async fn import_image(
        &self,
        binary: Vec<u8>,
        content_type: &str,
        input: GenerateImageInput,
    ) -> InfraResult<GenerateImageResult>;
}

/// 모듈 산출 파일의 미디어 편입 — ModuleManager(leaf)가 MediaManager(leaf)를 통째로 잡지 않게
/// 끼우는 좁은 포트. `IImageImportPort` 와 같은 이유, 반대 방향(들어오는 업로드가 아니라
/// 나가는 산출물). save 를 경유하므로 magic byte 게이트가 모듈 산출물에도 똑같이 적용된다.
#[async_trait::async_trait]
pub trait IMediaIntakePort: Send + Sync {
    async fn intake(
        &self,
        binary: Vec<u8>,
        content_type: &str,
        opts: MediaSaveOptions,
    ) -> InfraResult<MediaSaveResult>;

    /// Hold a place for a file still being made elsewhere (`status: "rendering"`, no bytes),
    /// expected until `wait_until` (epoch ms). Its address is final, so a chat card can show
    /// "being made" there now and the file itself later.
    async fn reserve(
        &self,
        content_type: &str,
        opts: MediaSaveOptions,
        wait_until: i64,
    ) -> InfraResult<MediaSaveResult> {
        let _ = (content_type, opts, wait_until);
        Err("this media store cannot hold a place for a file".to_string())
    }

    /// Put the arrived file into a held place — through the same type gate as `intake`.
    async fn fill(
        &self,
        slug: &str,
        binary: Vec<u8>,
        content_type: &str,
    ) -> InfraResult<MediaSaveResult> {
        let _ = (slug, binary, content_type);
        Err("this media store cannot hold a place for a file".to_string())
    }

    /// Mark a held place as failed, so whatever shows it stops waiting.
    async fn fail(&self, slug: &str, error: &str) -> InfraResult<()> {
        let _ = (slug, error);
        Err("this media store cannot hold a place for a file".to_string())
    }
}

/// `Arc<MediaManager>` → `IMediaIntakePort` 어댑터.
pub struct MediaIntake(pub Arc<MediaManager>);

#[async_trait::async_trait]
impl IMediaIntakePort for MediaIntake {
    async fn intake(
        &self,
        binary: Vec<u8>,
        content_type: &str,
        opts: MediaSaveOptions,
    ) -> InfraResult<MediaSaveResult> {
        let saved = self.0.save(&binary, content_type, opts).await?;
        // The media panel listens for `media:refresh` and image generation, upload and delete all
        // announce themselves — a module's product did not, so a rendered track or a generated
        // deck landed in the store and the grid kept showing what it had until a reload
        // (사용자 2026-08-21: "미디어에 새 파일 f5해야 나오는듯 실시간 갱신안되고").
        //
        // It goes here rather than in `save`, which uploads also use and whose caller already
        // emits — one announcement per arrival, and this narrow port is the one every module
        // product comes through, so every module gets it without declaring anything.
        if let Some(event) = &self.0.event {
            event.notify_media(serde_json::json!({
                "slug": saved.slug,
                "source": "module",
            }));
        }
        Ok(saved)
    }

    async fn reserve(
        &self,
        content_type: &str,
        opts: MediaSaveOptions,
        wait_until: i64,
    ) -> InfraResult<MediaSaveResult> {
        let saved = self.0.media.reserve(&opts, content_type, wait_until).await?;
        if let Some(event) = &self.0.event {
            event.notify_media(serde_json::json!({ "slug": saved.slug, "source": "module" }));
        }
        Ok(saved)
    }

    async fn fill(
        &self,
        slug: &str,
        binary: Vec<u8>,
        content_type: &str,
    ) -> InfraResult<MediaSaveResult> {
        let saved = self.0.fill_reserved(slug, &binary, content_type).await?;
        if let Some(event) = &self.0.event {
            event.notify_media(serde_json::json!({ "slug": saved.slug, "source": "module" }));
        }
        Ok(saved)
    }

    async fn fail(&self, slug: &str, error: &str) -> InfraResult<()> {
        let Some(rec) = self.0.media.stat(slug).await? else {
            return Err(format!("no held place {slug:?}"));
        };
        // A place that already holds its file stays done — a late failure report changes nothing.
        if rec.status.as_deref() != Some("rendering") {
            return Ok(());
        }
        self.0
            .media
            .update_meta(slug, &serde_json::json!({ "status": "error", "errorMsg": error }))
            .await?;
        if let Some(event) = &self.0.event {
            event.notify_media(serde_json::json!({ "slug": slug, "source": "module" }));
        }
        Ok(())
    }
}

/// `Arc<MediaManager>` → `IImageImportPort` 어댑터.
/// (MediaManager 의 이미지 메서드가 `self: &Arc<Self>` 라 trait 을 직접 impl 할 수 없다.)
pub struct MediaImageImporter(pub Arc<MediaManager>);

#[async_trait::async_trait]
impl IImageImportPort for MediaImageImporter {
    async fn import_image(
        &self,
        binary: Vec<u8>,
        content_type: &str,
        input: GenerateImageInput,
    ) -> InfraResult<GenerateImageResult> {
        self.0.import_image(binary, content_type, input).await
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceImageInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
}


/// How a reference image is named in the record: the identity, never the bytes.
///
/// A base64 reference is megabytes and would bloat every meta file it touched, so it is
/// recorded by size alone. Naming it at all is the point: a sheet drawn with a reference
/// and one drawn without look the same afterwards, and telling them apart is what an A/B
/// on this generator needs.
fn reference_identity(r: Option<&ReferenceImageInput>) -> Option<String> {
    let r = r?;
    if let Some(s) = r.slug.as_deref().filter(|v| !v.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(u) = r.url.as_deref().filter(|v| !v.is_empty()) {
        return Some(u.to_string());
    }
    r.base64
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|b| format!("base64 ({} bytes)", b.len()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateImageResult {
    pub url: String,
    #[serde(rename = "thumbnailUrl", default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<MediaVariant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blurhash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    pub slug: String,
    #[serde(rename = "revisedPrompt", default, skip_serializing_if = "Option::is_none")]
    pub revised_prompt: Option<String>,
    #[serde(rename = "modelId")]
    pub model_id: String,
    #[serde(rename = "aspectRatio", default, skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<String>,
    #[serde(rename = "costUsd", default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

// ── 헬퍼 함수 (옛 TS 1:1) ────────────────────────────────────────────────────

/// `"1024x1024"` / `"1024"` / `None` → `(width, height)`.
/// 미설정 시 1024x1024 default — placeholder 용 (백그라운드에서 실제 크기로 교체).
fn parse_size_hint(size: Option<&str>) -> (u32, u32) {
    let s = match size {
        Some(s) => s,
        None => return (1024, 1024),
    };
    if let Some((w_str, h_str)) = s.split_once('x') {
        if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
            return (w, h);
        }
    }
    if let Ok(single) = s.parse::<u32>() {
        if single > 0 {
            return (single, single);
        }
    }
    (1024, 1024)
}

/// `"16:9"` → `Some((16, 9))` / 잘못된 포맷은 `None`.
fn parse_aspect_ratio(s: &str) -> Option<(u32, u32)> {
    let trimmed = s.trim();
    let (w_str, h_str) = trimmed.split_once(':')?;
    let w = w_str.trim().parse::<u32>().ok()?;
    let h = h_str.trim().parse::<u32>().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

/// 원본 치수에 target ratio 적용 — 한 축 고정, 다른 축 깎음 (옛 TS computeCropDims 1:1).
fn compute_crop_dims(orig_w: u32, orig_h: u32, rw: u32, rh: u32) -> (u32, u32) {
    let orig_ratio = orig_w as f32 / orig_h as f32;
    let target_ratio = rw as f32 / rh as f32;
    if orig_ratio > target_ratio {
        // 원본이 더 가로로 넓음 → height 기준 width 깎음
        ((orig_h as f32 * target_ratio).round() as u32, orig_h)
    } else {
        // 원본이 더 세로로 김 → width 기준 height 깎음
        (orig_w, (orig_w as f32 / target_ratio).round() as u32)
    }
}

/// `"png"` / `"image/png"` → ImageFormat. 미지원 시 `Png` 폴백 (일반 로직).
/// 헬퍼 — 외부 호출 시점에 사용 (현재 generate_image 안 format_to_string 으로 충분).
#[allow(dead_code)]
fn parse_format(s: &str) -> ImageFormat {
    match s.to_lowercase().as_str() {
        "webp" | "image/webp" => ImageFormat::Webp,
        "avif" | "image/avif" => ImageFormat::Avif,
        "jpeg" | "jpg" | "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
        _ => ImageFormat::Png,
    }
}

/// content_type → 확장자. 옛 TS finalizeBase 의 ext 결정 1:1.
fn ext_from_content_type(ct: &str) -> &'static str {
    if ct.contains("jpeg") || ct.contains("jpg") {
        "jpg"
    } else if ct.contains("webp") {
        "webp"
    } else if ct.contains("avif") {
        "avif"
    } else {
        "png"
    }
}

/// `serde_json::Value` (string 또는 object) → CropPosition. 옛 TS focusPoint 1:1.
fn parse_focus_point(v: &serde_json::Value) -> crate::ports::CropPosition {
    use crate::ports::CropPosition;
    if let Some(s) = v.as_str() {
        return match s {
            "attention" => CropPosition::Attention,
            "entropy" => CropPosition::Entropy,
            _ => CropPosition::Center,
        };
    }
    if let Some(obj) = v.as_object() {
        let x = obj.get("x").and_then(|v| v.as_f64()).unwrap_or(0.5) as f32;
        let y = obj.get("y").and_then(|v| v.as_f64()).unwrap_or(0.5) as f32;
        return CropPosition::Focus { x, y };
    }
    CropPosition::Attention
}

/// Opaque-MIME rescue: when the declared type is `application/octet-stream`, the filename
/// hint's extension is adopted — but only from an allowlist, and only when the bytes agree.
/// (A hint is the uploader's claim too; the magic keeps it honest, same as every other gate
/// on this door.)
fn ext_from_hint_for_opaque(hint: Option<&str>, binary: &[u8]) -> Option<&'static str> {
    let ext = hint?.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "mxl" if binary.starts_with(b"PK") => Some("mxl"),
        "musicxml" if binary.iter().take(16).any(|b| *b == b'<') => Some("musicxml"),
        "xml" if binary.iter().take(16).any(|b| *b == b'<') => Some("xml"),
        "mid" | "midi" if binary.starts_with(b"MThd") => Some("mid"),
        "mp4" | "m4v" if binary.len() > 8 && &binary[4..8] == b"ftyp" => Some("mp4"),
        "mov" if binary.len() > 8 && &binary[4..8] == b"ftyp" => Some("mov"),
        // LRC is plain text whose only signature is its timestamp/metadata tags — the same
        // take-16 leniency the XML rows get (BOM or a blank line may precede the first tag).
        "lrc" if binary.iter().take(16).any(|b| *b == b'[') => Some("lrc"),
        _ => None,
    }
}

/// Audio / MIDI magic bytes — the intake gate for the non-image half of the media door.
///
/// Mirrors `detect_image_ext` in shape and in reason: the declared content type is the
/// uploader's CLAIM, and a claim that lets any bytes into a store that pages, modules and the
/// media store all read from needs the file to actually be what it says. Returns the canonical
/// extension so the claim cannot ride in with a lying one.
fn detect_audio_ext(binary: &[u8]) -> Option<&'static str> {
    if binary.len() < 12 {
        return None;
    }
    // MIDI — "MThd"
    if binary.starts_with(b"MThd") {
        return Some("mid");
    }
    // WAV — RIFF....WAVE
    if binary.starts_with(b"RIFF") && &binary[8..12] == b"WAVE" {
        return Some("wav");
    }
    // OGG — "OggS"
    if binary.starts_with(b"OggS") {
        return Some("ogg");
    }
    // FLAC — "fLaC"
    if binary.starts_with(b"fLaC") {
        return Some("flac");
    }
    // M4A / MP4 audio — "ftyp" at offset 4 (M4A , mp42, isom …)
    if &binary[4..8] == b"ftyp" {
        return Some("m4a");
    }
    // WebM — EBML header 1A 45 DF A3
    if binary.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("webm");
    }
    // MP3 — ID3 tag, or a bare MPEG frame sync (0xFFEx)
    if binary.starts_with(b"ID3") || (binary[0] == 0xFF && (binary[1] & 0xE0) == 0xE0) {
        return Some("mp3");
    }
    None
}

/// Is this declared content type in the audio/MIDI family this gate covers?
fn is_audio_content_type(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.starts_with("audio/") || ct == "application/ogg"
}

/// Video magic bytes — same gate, video shape. Measured 2026-08-25: the first real
/// video/mp4 through the door (the motion module's render) fell past every family and
/// was stored as `.bin` — served as octet-stream, browsers download instead of playing.
///
/// The `ftyp` box covers MP4 video, QuickTime and M4A audio; the major brand separates them
/// (M4A /M4B  = the audio family's business, `qt  ` = QuickTime, everything else = MP4). WebM's
/// EBML header is likewise shared with audio WebM — a declared video/* claim picking this
/// branch is what disambiguates, exactly as the audio gate trusts audio/* + EBML.
fn detect_video_ext(binary: &[u8]) -> Option<&'static str> {
    if binary.len() < 12 {
        return None;
    }
    if &binary[4..8] == b"ftyp" {
        return match &binary[8..12] {
            b"M4A " | b"M4B " => None, // audio-branded — the audio family owns it
            // A QuickTime movie keeps its own name. Stored as .mp4 it was served and downloaded
            // under a type it is not (2026-12-18: muse uploaded test.mov, it landed as .mp4).
            b"qt  " => Some("mov"),
            _ => Some("mp4"),
        };
    }
    if binary.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("webm");
    }
    None
}

/// Is this declared content type in the video family?
fn is_video_content_type(content_type: &str) -> bool {
    content_type.to_ascii_lowercase().starts_with("video/")
}

/// Document family the media door accepts — declared content type → canonical extension.
///
/// PDF announces itself in its own bytes; the OOXML trio and HWPX are all ZIP containers,
/// indistinguishable by magic alone, so for those the declared type picks the extension and the
/// gate below only verifies the container is really a ZIP.
fn document_ext_for_content_type(content_type: &str) -> Option<&'static str> {
    match content_type.to_ascii_lowercase().as_str() {
        "application/pdf" => Some("pdf"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some("pptx")
        }
        // Hancom never settled on one registered type; these are the ones seen in the wild.
        "application/vnd.hancom.hwpx" | "application/haansofthwpx" | "application/hwp+zip" => {
            Some("hwpx")
        }
        // Files handed over in a conversation (an outside assistant's archive, notes, a table).
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        "text/markdown" => Some("md"),
        "text/plain" => Some("txt"),
        "text/csv" => Some("csv"),
        _ => None,
    }
}

/// Document magic check — same reason as `detect_audio_ext`: the declared type is a claim, and
/// the store serves these bytes back to browsers and modules.
fn document_magic_ok(binary: &[u8], ext: &str) -> bool {
    if binary.len() < 4 {
        return false;
    }
    match ext {
        "pdf" => binary.starts_with(b"%PDF"),
        // Text has no signature; what makes it text is that it decodes and holds no NUL.
        "md" | "txt" | "csv" => !binary.contains(&0) && std::str::from_utf8(binary).is_ok(),
        // docx / xlsx / pptx / hwpx / zip — all ZIP (OOXML / OCF): PK\x03\x04
        _ => binary.starts_with(b"PK\x03\x04"),
    }
}

/// 이미지 magic byte 검증 — JPEG / PNG / WebP / GIF 만 허용.
/// SVG / HTML / SWF 등 XSS 위험 형식 차단. 응답: 확장자 (jpg / png / webp / gif).
pub(crate) fn detect_image_ext(binary: &[u8]) -> Option<&'static str> {
    if binary.len() < 12 {
        return None;
    }
    // JPEG — FF D8 FF
    if binary[0] == 0xFF && binary[1] == 0xD8 && binary[2] == 0xFF {
        return Some("jpg");
    }
    // PNG — 89 50 4E 47 0D 0A 1A 0A
    if &binary[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    // GIF — 47 49 46 38 (37|39) 61
    if &binary[..6] == b"GIF87a" || &binary[..6] == b"GIF89a" {
        return Some("gif");
    }
    // WebP — RIFF....WEBP
    if &binary[..4] == b"RIFF" && &binary[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

/// `lib/media-url.ts` `parseMediaUrl` 1:1 — `/user/media/<slug>.<ext>` 형식 파싱.
/// 절대 URL 도 path 추출 후 동일 로직.
fn parse_media_url(url: &str) -> Option<(MediaScope, String, String)> {
    // 절대 URL 처리 — `https://example.com/user/media/abc.png` → path 만 추출
    let path = if let Some(idx) = url.find("//") {
        let after_scheme = &url[idx + 2..];
        match after_scheme.find('/') {
            Some(p) => &after_scheme[p..],
            None => return None,
        }
    } else {
        url
    };
    // `/user/media/<slug>.<ext>` 또는 `/system/media/<slug>.<ext>`
    let parts: Vec<&str> = path.trim_start_matches('/').splitn(3, '/').collect();
    if parts.len() < 3 {
        return None;
    }
    let scope = match parts[0] {
        "user" => MediaScope::User,
        "system" => MediaScope::System,
        _ => return None,
    };
    if parts[1] != "media" {
        return None;
    }
    let filename = parts[2];
    let (slug, ext) = filename.rsplit_once('.')?;
    Some((scope, slug.to_string(), ext.to_string()))
}

// ── MediaManager ─────────────────────────────────────────────────────────────

pub struct MediaManager {
    media: Arc<dyn IMediaPort>,
    /// IImageGenPort + IImageProcessorPort + IVaultPort + ILogPort — Step 2d 설정.
    /// 모두 Optional builder — 주입되기 전엔 thin wrapper (옛 호환).
    image_gen: Option<Arc<dyn IImageGenPort>>,
    processor: Option<Arc<dyn IImageProcessorPort>>,
    vault: Option<Arc<dyn IVaultPort>>,
    log: Option<Arc<dyn ILogPort>>,
    /// Cross-call hooks (옛 TS Core facade 의 startImageGeneration / generateImage 패턴 1:1):
    /// - cost: ImageGenResult.cost_usd 설정되어 있으면 자동 record_llm_cost (CostManager)
    /// - status: 이미지 생성 시작 → start, 완료 → done, 실패 → fail (StatusManager / 어드민 ActiveJobsIndicator)
    /// - event: 미디어 SSE refresh + status 변경 broadcast (EventManager / MediaPanel)
    cost: Option<Arc<CostManager>>,
    status: Option<Arc<StatusManager>>,
    event: Option<Arc<EventManager>>,
}

impl MediaManager {
    pub fn new(media: Arc<dyn IMediaPort>) -> Self {
        Self {
            media,
            image_gen: None,
            processor: None,
            vault: None,
            log: None,
            cost: None,
            status: None,
            event: None,
        }
    }

    pub fn with_image_gen(mut self, image_gen: Arc<dyn IImageGenPort>) -> Self {
        self.image_gen = Some(image_gen);
        self
    }

    pub fn with_processor(mut self, processor: Arc<dyn IImageProcessorPort>) -> Self {
        self.processor = Some(processor);
        self
    }

    pub fn with_vault(mut self, vault: Arc<dyn IVaultPort>) -> Self {
        self.vault = Some(vault);
        self
    }

    pub fn with_log(mut self, log: Arc<dyn ILogPort>) -> Self {
        self.log = Some(log);
        self
    }

    /// Cross-call hooks (옛 TS Core facade 패턴 1:1) — 주입되면 자동 forward.
    pub fn with_cost(mut self, cost: Arc<CostManager>) -> Self {
        self.cost = Some(cost);
        self
    }

    pub fn with_status(mut self, status: Arc<StatusManager>) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_event(mut self, event: Arc<EventManager>) -> Self {
        self.event = Some(event);
        self
    }

    fn log_info(&self, msg: &str) {
        if let Some(log) = &self.log {
            log.info(msg);
        }
    }

    fn log_error(&self, msg: &str) {
        if let Some(log) = &self.log {
            log.error(msg);
        }
    }

    // ── 이미지 모델·기본값 (Vault 영속) ─────────────────────────────────────

    pub fn get_image_model(&self) -> String {
        if let Some(vault) = &self.vault {
            if let Some(stored) = vault.get_secret(VK_IMAGE_MODEL).filter(|s| !s.is_empty()) {
                return stored;
            }
        }
        self.image_gen
            .as_ref()
            .map(|g| g.get_model_id())
            .unwrap_or_default()
    }

    pub fn set_image_model(&self, model_id: &str) -> InfraResult<()> {
        let vault = self
            .vault
            .as_ref()
            .ok_or_else(|| crate::i18n::t("core.error.media.vault_unset", None, &[]))?;
        if vault.set_secret(VK_IMAGE_MODEL, model_id) {
            Ok(())
        } else {
            Err(crate::i18n::t("core.error.media.vault_save_failed", None, &[]))
        }
    }

    pub fn get_image_default_size(&self) -> Option<String> {
        self.vault
            .as_ref()
            .and_then(|v| v.get_secret(VK_IMAGE_SIZE))
            .filter(|s| !s.is_empty())
    }

    pub fn set_image_default_size(&self, size: Option<&str>) -> InfraResult<()> {
        let vault = self
            .vault
            .as_ref()
            .ok_or_else(|| crate::i18n::t("core.error.media.vault_unset", None, &[]))?;
        let ok = match size {
            None => vault.delete_secret(VK_IMAGE_SIZE),
            Some(s) => vault.set_secret(VK_IMAGE_SIZE, s),
        };
        if ok {
            Ok(())
        } else {
            Err(crate::i18n::t("core.error.media.vault_save_failed", None, &[]))
        }
    }

    pub fn get_image_default_quality(&self) -> Option<String> {
        self.vault
            .as_ref()
            .and_then(|v| v.get_secret(VK_IMAGE_QUALITY))
            .filter(|s| !s.is_empty())
    }

    pub fn set_image_default_quality(&self, quality: Option<&str>) -> InfraResult<()> {
        let vault = self
            .vault
            .as_ref()
            .ok_or_else(|| crate::i18n::t("core.error.media.vault_unset", None, &[]))?;
        let ok = match quality {
            None => vault.delete_secret(VK_IMAGE_QUALITY),
            Some(q) => vault.set_secret(VK_IMAGE_QUALITY, q),
        };
        if ok {
            Ok(())
        } else {
            Err(crate::i18n::t("core.error.media.vault_save_failed", None, &[]))
        }
    }

    pub fn list_image_models(&self) -> Vec<ImageModelInfo> {
        self.image_gen
            .as_ref()
            .map(|g| g.list_models())
            .unwrap_or_default()
    }

    /// SEO 설정 `system:module:seo:settings` 의 image_* 필드 1:1 — 옛 TS getImageSettings.
    /// 미설정 / 파싱 실패 시 default 폴백.
    pub fn get_image_settings(&self) -> SeoImageSettings {
        let Some(vault) = &self.vault else {
            return SeoImageSettings::default();
        };
        let Some(raw) = vault.get_secret(&vk_module_settings("seo")) else {
            return SeoImageSettings::default();
        };
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return SeoImageSettings::default(),
        };
        let Some(obj) = parsed.as_object() else {
            return SeoImageSettings::default();
        };
        let mut s = SeoImageSettings::default();
        if let Some(v) = obj.get("imageWebp").and_then(|v| v.as_bool()) {
            s.webp = v;
        }
        if let Some(v) = obj.get("imageAvif").and_then(|v| v.as_bool()) {
            s.avif = v;
        }
        if let Some(v) = obj.get("imageThumbnail").and_then(|v| v.as_bool()) {
            s.thumbnail = v;
        }
        if let Some(v) = obj.get("imageBlurhash").and_then(|v| v.as_bool()) {
            s.blurhash = v;
        }
        if let Some(v) = obj.get("imageStripExif").and_then(|v| v.as_bool()) {
            s.strip_exif = v;
        }
        if let Some(v) = obj.get("imageProgressive").and_then(|v| v.as_bool()) {
            s.progressive = v;
        }
        if let Some(v) = obj.get("imageKeepOriginal").and_then(|v| v.as_bool()) {
            s.keep_original = v;
        }
        if let Some(q) = obj.get("imageDefaultQuality") {
            if let Some(n) = q.as_u64() {
                s.default_quality = n.min(100) as u8;
            } else if let Some(s_str) = q.as_str() {
                if let Ok(n) = s_str.parse::<u8>() {
                    s.default_quality = n;
                }
            }
        }
        // imageVariants — 옛 TS 의 array OR CSV string 둘 다 허용 (일반 로직).
        if let Some(v) = obj.get("imageVariants") {
            let parsed_variants: Vec<i64> = if let Some(arr) = v.as_array() {
                arr.iter()
                    .filter_map(|x| x.as_i64().filter(|n| *n > 0))
                    .collect()
            } else if let Some(s_str) = v.as_str() {
                s_str
                    .split(',')
                    .filter_map(|t| t.trim().parse::<i64>().ok().filter(|n| *n > 0))
                    .collect()
            } else {
                Vec::new()
            };
            if !parsed_variants.is_empty() {
                s.variants = parsed_variants;
            }
        }
        s
    }

    // ── 미디어 CRUD (IMediaPort thin wrapper) ───────────────────────────────

    pub async fn save(
        &self,
        binary: &[u8],
        content_type: &str,
        opts: MediaSaveOptions,
    ) -> InfraResult<MediaSaveResult> {
        // A declared audio type must BE audio. The image paths carry their own guard
        // (detect_image_ext on the data-url door); audio arrives through this one, and without a
        // check the declared type would be the only truth in the record — every later consumer
        // (the player, a MIDI parser, the sing module) would inherit an unverified claim. The
        // sniffed extension also overrides the declared one, so "audio/mpeg" carrying a WAV is
        // stored as the WAV it is rather than the mp3 it claimed.
        let mut opts = opts;
        gate_declared_type(binary, content_type, &mut opts)?;
        self.media.save(binary, content_type, &opts).await
    }

    /// Fill a held place (`IMediaPort::reserve`) with the file that arrived for it. The bytes pass
    /// the same declared-type gate as `save`, plus the raster image check the data-url door uses,
    /// because this file comes from outside. The address keeps its slug; its extension follows
    /// what the bytes are.
    pub async fn fill_reserved(
        &self,
        slug: &str,
        binary: &[u8],
        content_type: &str,
    ) -> InfraResult<MediaSaveResult> {
        let Some(rec) = self.media.stat(slug).await? else {
            return Err(format!("no held place {slug:?} — it was deleted from the media store"));
        };
        let mut opts = MediaSaveOptions::default();
        gate_declared_type(binary, content_type, &mut opts)?;
        if content_type.to_ascii_lowercase().starts_with("image/") {
            let Some(ext) = detect_image_ext(binary) else {
                return Err(format!("the bytes are not a {content_type} image"));
            };
            opts.ext = Some(ext.to_string());
        }
        let scope = rec.scope.unwrap_or(MediaScope::User);
        self.media
            .finalize_base(slug, scope.as_str(), binary, content_type, opts.ext.as_deref())
            .await?;
        self.media
            .update_meta(
                slug,
                &serde_json::json!({ "status": "done", "errorMsg": null, "waitUntil": null }),
            )
            .await?;
        let ext = self
            .media
            .stat(slug)
            .await?
            .map(|r| r.ext)
            .ok_or_else(|| format!("held place {slug:?} vanished while it was filled"))?;
        Ok(MediaSaveResult {
            slug: slug.to_string(),
            url: format!("/{}/media/{}.{}", scope.as_str(), slug, ext),
            thumbnail_url: None,
            variants: Vec::new(),
            blurhash: None,
            width: None,
            height: None,
            bytes: binary.len() as i64,
        })
    }
}

/// The declared-type gate every intake passes: a declared audio, video or document type must be
/// what its bytes say, and the sniffed extension wins over the declared one. Images carry their
/// own check where they enter. Fills `opts.ext` when the caller left it empty.
fn gate_declared_type(
    binary: &[u8],
    content_type: &str,
    opts: &mut MediaSaveOptions,
) -> InfraResult<()> {
    if is_audio_content_type(content_type) {
        match detect_audio_ext(binary) {
            Some(ext) => {
                if opts.ext.as_deref().unwrap_or("").is_empty() {
                    opts.ext = Some(ext.to_string());
                }
            }
            None => {
                return Err(crate::i18n::t(
                    "core.error.media.audio_magic_mismatch",
                    None,
                    &[("type", content_type)],
                ));
            }
        }
    } else if is_video_content_type(content_type) {
        // Same gate, video shape: a declared video must BE a video container.
        match detect_video_ext(binary) {
            Some(ext) => {
                if opts.ext.as_deref().unwrap_or("").is_empty() {
                    opts.ext = Some(ext.to_string());
                }
            }
            None => {
                return Err(crate::i18n::t(
                    "core.error.media.video_magic_mismatch",
                    None,
                    &[("type", content_type)],
                ));
            }
        }
    } else if let Some(doc_ext) = document_ext_for_content_type(content_type) {
        // Same gate, document shape: a declared document must BE that document family.
        if !document_magic_ok(binary, doc_ext) {
            return Err(crate::i18n::t(
                "core.error.media.document_magic_mismatch",
                None,
                &[("type", content_type)],
            ));
        }
        if opts.ext.as_deref().unwrap_or("").is_empty() {
            opts.ext = Some(doc_ext.to_string());
        }
    }
    if content_type.eq_ignore_ascii_case("application/octet-stream")
        && opts.ext.as_deref().unwrap_or("").is_empty()
    {
        // The browser has no MIME for many score formats (measured: MuseScore's own .mxl
        // uploads as octet-stream), so the original filename's extension is the only truth
        // the caller still holds. Allowlisted + magic-checked, it beats stamping ".bin" -
        // which strips the one thing every later reader keys on.
        if let Some(ext) = ext_from_hint_for_opaque(opts.filename_hint.as_deref(), binary) {
            opts.ext = Some(ext.to_string());
        }
    }
    Ok(())
}

impl MediaManager {
    /// 채팅 첨부 이미지 임시 저장 — sharp 0 (raw). 보안 검증 통과 후 IMediaPort 위임.
    /// Args: dataUrl (`data:image/...;base64,...`). Response: `/user/attachments/<slug>.<ext>` URL.
    /// 30일 후 cleanup_old_attachments 가 자동 삭제. 미디어 (`/user/media/`) 와 분리.
    pub async fn save_temp_attachment(&self, data_url: &str) -> InfraResult<String> {
        // dataUrl 파싱 — "data:image/png;base64,..."
        if !data_url.starts_with("data:") {
            return Err(crate::i18n::t("core.error.media.data_url_invalid", None, &[]));
        }
        let comma = data_url.find(',').ok_or_else(|| {
            crate::i18n::t("core.error.media.data_url_no_comma", None, &[])
        })?;
        let header = &data_url[5..comma]; // "image/png;base64"
        let b64 = &data_url[comma + 1..];

        // content-type 추출
        let semicolon = header.find(';').unwrap_or(header.len());
        let content_type = &header[..semicolon];
        if !content_type.starts_with("image/") {
            return Err(crate::i18n::t(
                "core.error.media.image_mime_only",
                None,
                &[("type", content_type)],
            ));
        }

        // base64 → binary
        use base64::Engine;
        let binary = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| {
                crate::i18n::t(
                    "core.error.media.base64_decode_failed",
                    None,
                    &[("detail", &e.to_string())],
                )
            })?;

        // 크기 제한 — 10MB
        const MAX_BYTES: usize = 10 * 1024 * 1024;
        if binary.len() > MAX_BYTES {
            let size_kb = (binary.len() / 1024).to_string();
            return Err(crate::i18n::t(
                "core.error.media.attachment_too_large",
                None,
                &[("size_kb", &size_kb)],
            ));
        }

        // magic byte 검증 — JPEG / PNG / WebP / GIF 만. SVG 차단 (XSS 가드).
        let ext = detect_image_ext(&binary).ok_or_else(|| {
            crate::i18n::t("core.error.media.unsupported_image_format", None, &[])
        })?;

        self.media.save_temp_attachment(&binary, ext).await
    }

    /// 채팅 첨부 임시 이미지 read — `/user/attachments/<filename>` URL handler 가 호출.
    /// Returns: (binary, content_type). 미존재 시 Ok(None).
    pub async fn read_temp_attachment(
        &self,
        filename: &str,
    ) -> InfraResult<Option<(Vec<u8>, String)>> {
        self.media.read_temp_attachment(filename).await
    }

    /// 30일 retention cleanup — internal cron 이 6h 마다 호출.
    pub async fn cleanup_old_attachments(&self, retention_ms: i64) -> InfraResult<i64> {
        let cutoff = crate::utils::time::now_ms() - retention_ms;
        self.media.cleanup_old_attachments(cutoff).await
    }

    /// conv-scoped 첨부 저장 — `/user/attachments/<conv>/<name>`. 대화와 함께 살고 cascade 삭제됨
    /// (30일 cleanup 대상 아님). TTS 오디오 등 호출자 생성 미디어용 (caller 가 콘텐츠 신뢰성 책임).
    pub async fn save_conv_attachment(
        &self,
        conv: &str,
        name: &str,
        binary: &[u8],
    ) -> InfraResult<String> {
        self.media.save_conv_attachment(conv, name, binary).await
    }

    /// conv-scoped 첨부 존재 시 URL (캐시 히트 확인 — 없으면 None). 재생성 방지용.
    pub async fn conv_attachment_url(
        &self,
        conv: &str,
        name: &str,
    ) -> InfraResult<Option<String>> {
        self.media.conv_attachment_url(conv, name).await
    }

    /// conv-scoped 첨부 read — `/user/attachments/<conv>/<name>` serve handler 가 호출.
    pub async fn read_conv_attachment(
        &self,
        conv: &str,
        name: &str,
    ) -> InfraResult<Option<(Vec<u8>, String)>> {
        self.media.read_conv_attachment(conv, name).await
    }

    /// 대화 영구삭제 cascade — 그 대화의 첨부 디렉토리 삭제.
    pub async fn delete_conv_attachments(&self, conv: &str) -> InfraResult<()> {
        self.media.delete_conv_attachments(conv).await
    }

    pub async fn save_error_record(
        &self,
        opts: MediaSaveOptions,
        error_msg: &str,
    ) -> InfraResult<String> {
        self.media.save_error_record(&opts, error_msg).await
    }

    pub async fn read(
        &self,
        slug: &str,
    ) -> InfraResult<Option<(Vec<u8>, String, MediaFileRecord)>> {
        self.media.read(slug).await
    }

    pub async fn stat(&self, slug: &str) -> InfraResult<Option<MediaFileRecord>> {
        self.media.stat(slug).await
    }

    pub async fn remove(&self, slug: &str) -> InfraResult<()> {
        self.media.remove(slug).await
    }

    /// hub 격리 삭제 — hub_owner 지정 시 포트 `remove_owned`(hub 디렉토리 직접)로 위임.
    /// admin(None) = 기존 remove. 옛 list(limit 1000) 스캔 검증은 1000+ 항목 false-deny 였고,
    /// 검증 통과 후 remove() 가 admin scope 만 봐서 hub 미디어를 못 지우는 잠복도 있었음.
    pub async fn remove_owned(&self, slug: &str, hub_owner: Option<&str>) -> InfraResult<()> {
        match hub_owner.filter(|s| !s.is_empty()) {
            Some(ho) => self.media.remove_owned(slug, ho).await,
            None => self.media.remove(slug).await,
        }
    }

    pub async fn list(&self, opts: MediaListOpts) -> InfraResult<MediaListResult> {
        self.media.list(&opts).await
    }

    pub async fn update_meta(
        &self,
        slug: &str,
        patch: &serde_json::Value,
    ) -> InfraResult<()> {
        self.media.update_meta(slug, patch).await
    }

    /// og:image 외부 노출 안전성 — 미디어 URL 인 경우 status='done' && bytes>0 일 때만.
    /// 외부 URL 은 항상 true (우리 책임 X). 옛 TS `isMediaReady` 1:1.
    pub async fn is_media_ready(&self, url: &str) -> bool {
        if url.trim().is_empty() {
            return false;
        }
        let Some((_, slug, _)) = parse_media_url(url) else {
            return true; // 외부 URL — 통과
        };
        match self.media.stat(&slug).await {
            Ok(Some(record)) => {
                let status = record.status.as_deref().unwrap_or("done");
                status == "done" && record.bytes > 0
            }
            _ => false,
        }
    }

    /// `slug` 직접 — og:image 가드 단순화 버전 (옛 호환).
    pub async fn is_ready(&self, slug: &str) -> bool {
        match self.media.stat(slug).await {
            Ok(Some(record)) => {
                let done = record.status.as_deref().unwrap_or("done") == "done";
                done && record.bytes > 0
            }
            _ => false,
        }
    }

    // ── 이미지 생성·재생성 (옛 TS 1:1) ──────────────────────────────────────

    /// 미디어에서 재생성 — 기존 메타의 prompt/model/size/quality/aspectRatio 재추출 → 재실행.
    /// prompt 미설정 (legacy record) → error.
    pub async fn regenerate_image_by_slug(
        self: &Arc<Self>,
        slug: &str,
    ) -> InfraResult<(GenerateImageResult, String)> {
        self.regenerate_image_owned(slug, None).await
    }

    /// hub 격리 재생성 — hub_owner 지정 시 그 owner 의 미디어인지 확인 후 재생성하고,
    /// 결과도 같은 hub scope (`user/hub/<id>/media/`) 로 저장. admin(None) 무검사.
    /// 미소유 = 권한 거부. 프론트 가드 대신 core 강제.
    pub async fn regenerate_image_owned(
        self: &Arc<Self>,
        slug: &str,
        hub_owner: Option<&str>,
    ) -> InfraResult<(GenerateImageResult, String)> {
        // 소유 검증 + 메타 조회를 한 번에 — hub 는 포트 `stat_owned`(hub 디렉토리 직접, 옛
        // list(1000) 스캔 false-deny + admin-scope stat() 이 hub 미디어를 못 찾던 잠복 해소),
        // admin 은 기존 stat.
        let stat = match hub_owner.filter(|s| !s.is_empty()) {
            Some(ho) => self
                .media
                .stat_owned(slug, ho)
                .await?
                .ok_or_else(|| "이 자료에 접근할 권한이 없습니다.".to_string())?,
            None => self
                .media
                .stat(slug)
                .await?
                .ok_or_else(|| crate::i18n::t("core.error.media.not_found", None, &[]))?,
        };
        let prompt = stat
            .prompt
            .clone()
            .ok_or_else(|| crate::i18n::t("core.error.media.prompt_missing", None, &[]))?;
        let input = GenerateImageInput {
            prompt,
            model: stat.model.clone(),
            size: stat.size.clone(),
            quality: stat.quality.clone(),
            filename_hint: stat.filename_hint.clone(),
            scope: stat.scope,
            aspect_ratio: stat.aspect_ratio.clone(),
            // hub 재생성 결과도 같은 visitor scope 로 — admin 미디어로 새지 않게.
            hub_owner: hub_owner.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            ..Default::default()
        };
        let result = self.generate_image(input, None).await?;
        Ok((result, slug.to_string()))
    }

    /// 비동기 image_gen — 즉시 placeholder 저장 + slug/url 반환, 실제 생성은 백그라운드.
    /// AI image_gen 도구가 호출 → 즉시 URL 받아 page spec 저장 후 save_page 발행 가능.
    /// 사용자 페이지 reload 시 placeholder → 실제 이미지로 swap.
    ///
    /// Cross-call hooks (옛 TS Core facade 1:1):
    ///   - status.start (type='image', meta=async/promptPreview/model/scope)
    ///   - 백그라운드 완료: status.done + event.notify_media + cost.record (cost_usd 설정되어 있으면)
    ///   - 백그라운드 실패: status.fail + event.notify_media (error)
    ///   - placeholder 등장 즉시 event.notify_media (사용자가 "렌더링중" 카드 봄)
    /// Reserve the media records this request will fill, and generate in the
    /// background. Returns one (slug, url) per picture asked for, in order.
    ///
    /// The caller gets its URLs before anything is drawn — that is what lets a page be
    /// saved in the same turn — so a request for several has to reserve several up
    /// front. Any that the backend does not deliver are marked failed, the same as a
    /// single one that does not arrive.
    pub async fn start_generate(
        self: &Arc<Self>,
        input: GenerateImageInput,
    ) -> InfraResult<Vec<(String, String)>> {
        let processor = self
            .processor
            .as_ref()
            .ok_or_else(|| crate::i18n::t("core.error.media.image_processor_missing", None, &[]))?;
        let scope = input.scope.unwrap_or(MediaScope::User);

        // Cross-call hook 1: status.start — 어드민 ActiveJobsIndicator 가시화 (옛 TS 1:1)
        let status_job_id: Option<String> = if let Some(status) = &self.status {
            let prompt_preview: String = input.prompt.chars().take(80).collect();
            let model = input.model.clone().unwrap_or_else(|| self.get_image_model());
            let job = status.start(
                None,
                "image".to_string(),
                Some("이미지 생성 시작 (백그라운드)...".to_string()),
                None,
                serde_json::json!({
                    "promptPreview": prompt_preview,
                    "model": model,
                    "scope": scope.as_str(),
                    "async": true,
                }),
            );
            Some(job.id)
        } else {
            None
        };

        let (ph_w, ph_h) = parse_size_hint(input.size.as_deref());
        let placeholder = processor.create_placeholder(ph_w, ph_h).await?;

        let save_opts = MediaSaveOptions {
            ext: None,
            filename_hint: input.filename_hint.clone(),
            scope: Some(scope),
            prompt: Some(input.prompt.clone()),
            revised_prompt: None,
            model: Some(self.get_image_model()),
            size: input.size.clone(),
            quality: input.quality.clone(),
            aspect_ratio: input.aspect_ratio.clone(),
            reference_image: reference_identity(input.reference_image.as_ref()),
            source: Some("ai-generated".to_string()),
            hub_owner: input.hub_owner.clone(),
        };
        let want = input.count.unwrap_or(1).clamp(1, 8) as usize;
        let mut reserved: Vec<(String, String)> = Vec::with_capacity(want);
        for _ in 0..want {
            let saved = self
                .media
                .save(&placeholder, "image/png", &save_opts)
                .await?;
            // status='rendering' 마킹 — 미디어 UI 가 spinner / 빨간 테두리 분기
            let _ = self
                .media
                .update_meta(
                    &saved.slug,
                    &serde_json::json!({"status": "rendering"}),
                )
                .await;

            // Cross-call hook: placeholder 등장 즉시 미디어 SSE — "렌더링중" 카드 가시화 (옛 TS 1:1)
            if let Some(event) = &self.event {
                event.notify_media(serde_json::json!({
                    "slug": saved.slug,
                    "scope": scope.as_str(),
                }));
            }
            reserved.push((saved.slug.clone(), saved.url.clone()));
        }
        let saved_slug = reserved[0].0.clone();
        let saved_url = reserved[0].1.clone();

        self.log_info(&format!(
            "[MediaManager] startGenerate: placeholder slug={} url={} ({} 장) — 백그라운드 생성 시작",
            saved_slug, saved_url, want
        ));

        // 백그라운드 — generate_image existing_slug 모드. caller 즉시 반환.
        let mgr = self.clone();
        let bg_input = input.clone();
        let bg_slug = saved_slug.clone();
        let bg_rest: Vec<String> = reserved.iter().skip(1).map(|(s, _)| s.clone()).collect();
        let bg_scope = scope;
        let bg_status_id = status_job_id.clone();
        tokio::spawn(async move {
            let result = mgr.produce_image(bg_input, Some(&bg_slug), &bg_rest, None).await;
            match result {
                Ok(success) => {
                    // Cross-call hook 2: status.complete — 백그라운드 완료 (옛 TS 1:1)
                    if let (Some(status), Some(jid)) = (&mgr.status, &bg_status_id) {
                        status.complete(
                            jid,
                            Some(serde_json::json!({
                                "slug": success.slug,
                                "url": success.url,
                            })),
                        );
                    }
                    // Cross-call hook 3: event.notify_media — placeholder → 실제 이미지 swap 알림
                    if let Some(event) = &mgr.event {
                        event.notify_media(serde_json::json!({
                            "slug": success.slug,
                            "scope": bg_scope.as_str(),
                        }));
                    }
                    // Cross-call hook 4: cost.record — 비동기 흐름 (AiManager 못 받음, MediaManager 가 호출)
                    if let (Some(cost), Some(usd)) = (&mgr.cost, success.cost_usd) {
                        if usd > 0.0 {
                            cost.record(&success.model_id, 0, 0, 0, usd, Some("image_gen"));
                        }
                    }
                    // image_gen 자동 event hook 제거 (2026-06-14) — 루틴 생성 = Recall 사건 노이즈.
                }
                Err(e) => {
                    // Cross-call hook 2 (실패): status.fail
                    if let (Some(status), Some(jid)) = (&mgr.status, &bg_status_id) {
                        status.fail(jid, e.clone());
                    }
                    // Cross-call hook 3 (실패): event.notify_media error
                    if let Some(event) = &mgr.event {
                        event.notify_media(serde_json::json!({
                            "error": e,
                            "scope": bg_scope.as_str(),
                        }));
                    }
                    // Every record this request reserved, not just the first. A
                    // placeholder nobody marks stays "rendering" for ever and the
                    // gallery spins on a card that will never arrive.
                    for slug in std::iter::once(&bg_slug).chain(bg_rest.iter()) {
                        let _ = mgr
                            .media
                            .update_meta(
                                slug,
                                &serde_json::json!({"status": "error", "errorMsg": e}),
                            )
                            .await;
                    }
                    mgr.log_error(&format!(
                        "[MediaManager] 백그라운드 generate_image 실패 (slug={} scope={}): {e}",
                        bg_slug,
                        bg_scope.as_str()
                    ));
                }
            }
        });

        Ok(reserved)
    }

    /// AI image_gen 도구 → MediaManager.generate_image → 생성 + 후처리 + 저장.
    /// existing_slug 설정되어 있으면 placeholder 파일을 finalize_base 로 교체 (비동기 모드 완료 단계).
    pub async fn generate_image(
        self: &Arc<Self>,
        input: GenerateImageInput,
        existing_slug: Option<&str>,
    ) -> InfraResult<GenerateImageResult> {
        self.produce_image(input, existing_slug, &[], None).await
    }

    /// **이미 만들어진** 이미지 바이너리를 미디어에 편입 — 생성만 건너뛰고 후처리는 동일.
    ///
    /// 용도 = CLI(codex)가 자기 런타임 내장 이미지 도구로 만들어 놓은 산출물 수확. 그 경로는
    /// 우리 image_gen 포트를 안 타므로 바이너리만 들고 오는데, 예전엔 `IMediaPort.save` 로
    /// 원본만 저장해 variants·thumbnail·blurhash·해상도가 통째로 비었다(2026-07-27 실측 —
    /// 미디어에서 같은 종류 이미지가 경로에 따라 메타가 다르게 보였다).
    /// 후처리를 복제하지 않고 같은 파이프라인에 바이너리만 주입한다 = 구현 하나, 소비 둘.
    pub async fn import_image(
        self: &Arc<Self>,
        binary: Vec<u8>,
        content_type: &str,
        input: GenerateImageInput,
    ) -> InfraResult<GenerateImageResult> {
        let preset = ImageGenResult {
            binary,
            content_type: content_type.to_string(),
            width: None,
            height: None,
            revised_prompt: None,
            // 구독 CLI 산출물 = 별도 과금 없음(비용은 그 CLI 턴에 이미 잡힌다).
            cost_usd: None,
            extras: Vec::new(),
        };
        self.produce_image(input, None, &[], Some(preset)).await
    }

    /// generate_image / import_image 공용 본체. `preset` 이 있으면 생성 단계만 건너뛴다 —
    /// 크롭·저장·variants·썸네일·blurhash·메타 갱신·미디어 이벤트는 두 경로가 완전히 동일.
    ///
    /// `extra_slugs` = records already reserved for the pictures past the first, when
    /// this call asked for several. Filled in the order the backend drew them.
    pub(crate) async fn produce_image(
        self: &Arc<Self>,
        input: GenerateImageInput,
        existing_slug: Option<&str>,
        extra_slugs: &[String],
        preset: Option<ImageGenResult>,
    ) -> InfraResult<GenerateImageResult> {
        let started_at = SystemTime::now();
        // 편입 경로는 생성기가 필요 없다 — 키 미설정이어도 수확물은 미디어에 들어가야 한다.
        let image_gen: Option<&Arc<dyn IImageGenPort>> = match &preset {
            Some(_) => None,
            None => Some(
                self.image_gen
                    .as_ref()
                    .ok_or_else(|| crate::i18n::t("core.error.media.image_gen_missing", None, &[]))?,
            ),
        };
        let processor = self
            .processor
            .as_ref()
            .ok_or_else(|| {
                crate::i18n::t(
                    "core.error.media.image_processor_missing_postprocess",
                    None,
                    &[],
                )
            })?;

        let model_id = input
            .model
            .clone()
            .unwrap_or_else(|| self.get_image_model());
        let scope = input.scope.unwrap_or(MediaScope::User);
        let settings = self.get_image_settings();
        let size = input
            .size
            .clone()
            .or_else(|| self.get_image_default_size());
        let quality = input
            .quality
            .clone()
            .or_else(|| self.get_image_default_quality());
        self.log_info(&format!(
            "[MediaManager] [{model_id}] generate_image 시작: prompt={} size={} quality={}",
            input.prompt.chars().take(100).collect::<String>(),
            size.as_deref().unwrap_or("handler-default"),
            quality.as_deref().unwrap_or("handler-default")
        ));

        // 1) referenceImage resolve (image-to-image) — 편입 경로는 생성이 없어 불필요.
        let reference_image = match image_gen {
            Some(_) => self.resolve_reference_image(input.reference_image.as_ref()).await,
            None => None,
        };
        // A reference that would not resolve is not the same thing as no reference. Every layer
        // below here is happy to draw without one, so the caller gets a perfectly good picture of
        // the wrong thing and nothing in the stack says a word. Measured 2026-08-31: a
        // referenceImage.url naming a file with no media record generated a fresh character, and
        // the only complaint anywhere came from the model itself, inside its own transcript --
        // "the reference image isn't attached in the available conversation".
        if image_gen.is_some() && input.reference_image.is_some() && reference_image.is_none() {
            let asked = input
                .reference_image
                .as_ref()
                .map(|r| match (&r.slug, &r.url, &r.base64) {
                    (Some(s), _, _) => format!("slug={s}"),
                    (_, Some(u), _) => format!("url={u}"),
                    (_, _, Some(_)) => "base64".to_string(),
                    _ => "(비어 있음)".to_string(),
                })
                .unwrap_or_default();
            let msg = format!(
                "referenceImage 를 못 읽었습니다 ({asked}) — 참조 없이 생성하면 다른 그림이                  나오므로 중단합니다. slug 는 search_media 결과의 것이어야 하고, url 은                  미디어 저장소에 레코드가 있는 파일이어야 합니다."
            );
            self.log_error(&format!("[MediaManager] {msg}"));
            return Err(msg.into());
        }

        // 2) image_gen.generate — preset 이 있으면 그 바이너리를 그대로 쓴다(편입 경로).
        let gen_opts = ImageGenOpts {
            prompt: input.prompt.clone(),
            size: size.clone(),
            quality: quality.clone(),
            style: None,
            n: input.count,
            model: Some(model_id.clone()),
            reference_image,
        };
        let call_opts = ImageGenCallOpts {
            model: Some(model_id.clone()),
            corr_id: None,
        };
        let generated = match (preset, image_gen) {
            (Some(r), _) => Ok(r),
            (None, Some(g)) => g.generate(&gen_opts, &call_opts).await,
            // image_gen 부재는 위에서 이미 걸러진다(preset 없을 때만 required).
            (None, None) => Err(crate::i18n::t("core.error.media.image_gen_missing", None, &[])),
        };
        let gen_result = match generated {
            Ok(r) => r,
            Err(e) => {
                self.log_error(&format!("[MediaManager] [{model_id}] 생성 실패: {e}"));
                // 실패 기록 — 미디어에서 사용자가 prompt 보고 재시도/삭제 가능.
                //
                // Only when nobody is holding a record for this request. The background path
                // (`start_generate`) reserved a placeholder slug before spawning and stamps the
                // error onto THAT one when we return, so minting a second record here files the
                // same failure twice: one placeholder marked `error` and one 0-byte row with the
                // same prompt beside it. Measured 2026-08-30 — a single image_gen call left two
                // failed cards in the gallery, 57s apart. Same reasoning as the cost/event wrap
                // further down, which the background caller also owns.
                if existing_slug.is_some() {
                    return Err(e);
                }
                let err_opts = MediaSaveOptions {
                    filename_hint: input.filename_hint.clone(),
                    scope: Some(scope),
                    prompt: Some(input.prompt.clone()),
                    model: Some(model_id.clone()),
                    size: size.clone(),
                    quality: quality.clone(),
                    aspect_ratio: input.aspect_ratio.clone(),
                    reference_image: reference_identity(input.reference_image.as_ref()),
                    source: Some("ai-generated".to_string()),
                    hub_owner: input.hub_owner.clone(),
                    ..Default::default()
                };
                let _ = self.media.save_error_record(&err_opts, &e).await;
                return Err(e);
            }
        };
        let elapsed_ms = started_at.elapsed().map(|d| d.as_millis()).unwrap_or(0);
        self.log_info(&format!(
            "[MediaManager] [{model_id}] binary 수신 ({}ms, {} bytes, {})",
            elapsed_ms,
            gen_result.binary.len(),
            gen_result.content_type
        ));

        // 3) aspectRatio crop — 지정 시 base binary 교체
        let mut base_binary = gen_result.binary.clone();
        let base_content_type = gen_result.content_type.clone();
        let mut applied_aspect_ratio: Option<String> = None;
        let focus_point_value = input
            .focus_point
            .clone()
            .unwrap_or_else(|| serde_json::Value::String("attention".to_string()));
        if let Some(ar_str) = &input.aspect_ratio {
            if let Some((rw, rh)) = parse_aspect_ratio(ar_str) {
                if let Ok(meta) = processor.get_metadata(&base_binary).await {
                    if meta.width > 0 && meta.height > 0 {
                        let target = compute_crop_dims(meta.width, meta.height, rw, rh);
                        let diff = (meta.width as f32 / meta.height as f32
                            - rw as f32 / rh as f32)
                            .abs();
                        if diff < 0.01 {
                            applied_aspect_ratio = Some(ar_str.clone());
                        } else {
                            let crop_opts = ResizeOpts {
                                width: Some(target.0),
                                height: Some(target.1),
                                fit: Some(FitMode::Cover),
                                position: Some(parse_focus_point(&focus_point_value)),
                                strip_metadata: Some(settings.strip_exif),
                                ..Default::default()
                            };
                            match processor.process(&base_binary, &crop_opts).await {
                                Ok(cropped) => {
                                    base_binary = cropped;
                                    applied_aspect_ratio = Some(ar_str.clone());
                                }
                                Err(e) => self.log_info(&format!(
                                    "[MediaManager] crop 실패 ({e}) — 원본 유지"
                                )),
                            }
                        }
                    }
                }
            }
        }

        // 4) base 저장 또는 placeholder 교체
        let saved = if let Some(slug) = existing_slug {
            self.media
                .finalize_base(slug, scope.as_str(), &base_binary, &base_content_type, None)
                .await?;
            let final_ext = ext_from_content_type(&base_content_type);
            // revised_prompt 만 추가 갱신 — 다른 메타는 startGenerate 가 설정, 마지막 update_meta 에서 status='done'
            if let Some(rp) = &gen_result.revised_prompt {
                let _ = self
                    .media
                    .update_meta(slug, &serde_json::json!({"revisedPrompt": rp}))
                    .await;
            }
            MediaSaveResult {
                slug: slug.to_string(),
                url: format!("/{}/media/{}.{}", scope.as_str(), slug, final_ext),
                thumbnail_url: None,
                variants: Vec::new(),
                blurhash: None,
                width: None,
                height: None,
                bytes: base_binary.len() as i64,
            }
        } else {
            let save_opts = MediaSaveOptions {
                filename_hint: input.filename_hint.clone(),
                scope: Some(scope),
                prompt: Some(input.prompt.clone()),
                revised_prompt: gen_result.revised_prompt.clone(),
                model: Some(model_id.clone()),
                size: size.clone(),
                quality: quality.clone(),
                aspect_ratio: applied_aspect_ratio.clone(),
                reference_image: reference_identity(input.reference_image.as_ref()),
                source: Some("ai-generated".to_string()),
                hub_owner: input.hub_owner.clone(),
                ..Default::default()
            };
            self.media
                .save(&base_binary, &base_content_type, &save_opts)
                .await?
        };

        // 4b) The rest of the pictures, into the records this request already reserved.
        //
        // Each goes through `finalize_base` exactly as the first did, so a set of four
        // sheets carries the same variants, thumbnail and metadata as a single one —
        // the reason this path exists at all rather than a second, thinner save.
        let mut extra_urls: Vec<String> = Vec::new();
        for (slug, img) in extra_slugs.iter().zip(gen_result.extras.iter()) {
            match self
                .media
                .finalize_base(slug, scope.as_str(), &img.binary, &img.content_type, None)
                .await
            {
                Ok(_) => {
                    let ext = ext_from_content_type(&img.content_type);
                    let _ = self
                        .media
                        .update_meta(
                            slug,
                            &serde_json::json!({
                                "status": "done",
                                "revisedPrompt": gen_result.revised_prompt.clone(),
                            }),
                        )
                        .await;
                    if let Some(event) = &self.event {
                        event.notify_media(serde_json::json!({
                            "slug": slug,
                            "scope": scope.as_str(),
                        }));
                    }
                    extra_urls.push(format!("/{}/media/{}.{}", scope.as_str(), slug, ext));
                }
                Err(e) => {
                    self.log_error(&format!("[MediaManager] 추가 산출물 저장 실패 ({slug}): {e}"));
                    let _ = self
                        .media
                        .update_meta(
                            slug,
                            &serde_json::json!({"status": "error", "errorMsg": e}),
                        )
                        .await;
                }
            }
        }
        // Reserved but never drawn: say so rather than leaving a card spinning.
        if extra_slugs.len() > gen_result.extras.len() {
            for slug in extra_slugs.iter().skip(gen_result.extras.len()) {
                let _ = self
                    .media
                    .update_meta(
                        slug,
                        &serde_json::json!({
                            "status": "error",
                            "errorMsg": "the generator returned fewer pictures than were asked for",
                        }),
                    )
                    .await;
            }
        }

        // 5) 메타데이터 파싱
        let meta = processor.get_metadata(&base_binary).await.ok();
        let original_width = meta.as_ref().map(|m| m.width as i64);
        let original_height = meta.as_ref().map(|m| m.height as i64);

        // 6) variants 생성 — settings 기반
        let mut variants: Vec<MediaVariant> = Vec::new();
        let mut thumbnail_url: Option<String> = None;
        let mut blurhash: Option<String> = None;

        // 6-1) 원본 크기 WebP/AVIF (settings.webp/avif 활성 시)
        let mut full_formats: Vec<ImageFormat> = Vec::new();
        if settings.webp {
            full_formats.push(ImageFormat::Webp);
        }
        if settings.avif {
            full_formats.push(ImageFormat::Avif);
        }
        for format in &full_formats {
            let opts = ResizeOpts {
                format: Some(format.clone()),
                quality: Some(settings.default_quality),
                progressive: Some(settings.progressive),
                strip_metadata: Some(settings.strip_exif),
                ..Default::default()
            };
            let buf = match processor.process(&base_binary, &opts).await {
                Ok(b) => b,
                Err(_) => continue,
            };
            let format_str = format_to_string(format);
            let v_meta = MediaVariantMeta {
                width: original_width.unwrap_or(0),
                height: original_height,
                format: format_str.to_string(),
                bytes: buf.len() as i64,
            };
            if let Ok(url) = self
                .media
                .save_variant(&saved.slug, scope.as_str(), "full", format_str, &buf, &v_meta)
                .await
            {
                variants.push(MediaVariant {
                    width: original_width.unwrap_or(0),
                    height: original_height,
                    format: format_str.to_string(),
                    url,
                    bytes: buf.len() as i64,
                });
            }
        }

        // 6-2) 반응형 variants — 원본보다 작은 width 만
        for w in &settings.variants {
            if let Some(ow) = original_width {
                if *w >= ow {
                    continue;
                }
            }
            for format in &full_formats {
                let opts = ResizeOpts {
                    width: Some(*w as u32),
                    fit: Some(FitMode::Inside),
                    format: Some(format.clone()),
                    quality: Some(settings.default_quality),
                    progressive: Some(settings.progressive),
                    strip_metadata: Some(settings.strip_exif),
                    ..Default::default()
                };
                let buf = match processor.process(&base_binary, &opts).await {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                let format_str = format_to_string(format);
                let suffix = format!("{}w", w);
                let v_meta = MediaVariantMeta {
                    width: *w,
                    height: None,
                    format: format_str.to_string(),
                    bytes: buf.len() as i64,
                };
                if let Ok(url) = self
                    .media
                    .save_variant(&saved.slug, scope.as_str(), &suffix, format_str, &buf, &v_meta)
                    .await
                {
                    variants.push(MediaVariant {
                        width: *w,
                        height: None,
                        format: format_str.to_string(),
                        url,
                        bytes: buf.len() as i64,
                    });
                }
            }
        }

        // 6-3) 썸네일 256px webp (settings.thumbnail 활성 시)
        if settings.thumbnail {
            let opts = ResizeOpts {
                width: Some(256),
                fit: Some(FitMode::Inside),
                format: Some(ImageFormat::Webp),
                quality: Some(80),
                strip_metadata: Some(settings.strip_exif),
                ..Default::default()
            };
            if let Ok(buf) = processor.process(&base_binary, &opts).await {
                let v_meta = MediaVariantMeta {
                    width: 256,
                    height: None,
                    format: "webp".to_string(),
                    bytes: buf.len() as i64,
                };
                if let Ok(url) = self
                    .media
                    .save_variant(&saved.slug, scope.as_str(), "thumb", "webp", &buf, &v_meta)
                    .await
                {
                    thumbnail_url = Some(url);
                }
            }
        }

        // 6-4) blurhash LQIP
        if settings.blurhash {
            if let Ok(b) = processor.blurhash(&base_binary, None).await {
                blurhash = Some(b);
            }
        }

        // 7) 메타 update — variants/thumbnail/blurhash/width/height + status='done'
        let mut patch = serde_json::Map::new();
        patch.insert("status".to_string(), serde_json::json!("done"));
        if let Some(w) = original_width {
            patch.insert("width".to_string(), serde_json::json!(w));
        }
        if let Some(h) = original_height {
            patch.insert("height".to_string(), serde_json::json!(h));
        }
        if !variants.is_empty() {
            patch.insert(
                "variants".to_string(),
                serde_json::to_value(&variants).unwrap_or(serde_json::Value::Null),
            );
        }
        if let Some(t) = &thumbnail_url {
            patch.insert("thumbnailUrl".to_string(), serde_json::json!(t));
        }
        if let Some(b) = &blurhash {
            patch.insert("blurhash".to_string(), serde_json::json!(b));
        }
        let _ = self
            .media
            .update_meta(&saved.slug, &serde_json::Value::Object(patch))
            .await;

        let total_ms = started_at.elapsed().map(|d| d.as_millis()).unwrap_or(0);
        self.log_info(&format!(
            "[MediaManager] [{model_id}] 완료 ({}ms, slug={}, variants={})",
            total_ms,
            saved.slug,
            variants.len()
        ));

        let result = GenerateImageResult {
            url: saved.url.clone(),
            thumbnail_url,
            variants,
            blurhash,
            width: original_width.or(gen_result.width.map(|w| w as i64)),
            height: original_height.or(gen_result.height.map(|h| h as i64)),
            slug: saved.slug.clone(),
            revised_prompt: gen_result.revised_prompt.clone(),
            model_id: model_id.clone(),
            aspect_ratio: applied_aspect_ratio,
            cost_usd: gen_result.cost_usd,
        };

        // sync 경로 cross-call hooks (옛 TS Core.generateImage 1:1).
        // existing_slug 설정된 (start_generate 백그라운드) 경로는 caller 가 wrap 하므로 skip —
        // 본 hook 은 직접 호출 (채팅 이미지 모드 등) 에서만.
        if existing_slug.is_none() {
            // event.notify_media — 미디어 즉시 갱신
            if let Some(event) = &self.event {
                event.notify_media(serde_json::json!({
                    "slug": result.slug,
                    "scope": scope.as_str(),
                }));
            }
            // cost.record — costUsd 설정되어 있으면 LLM 비용 통계 누적 (옛 TS Core.recordLlmCost 1:1)
            if let (Some(cost), Some(usd)) = (&self.cost, result.cost_usd) {
                if usd > 0.0 {
                    cost.record(&result.model_id, 0, 0, 0, usd, Some("image_gen"));
                }
            }
            // image_gen 자동 event hook 제거 (2026-06-14) — 루틴 생성 = Recall 사건 노이즈.
        }

        Ok(result)
    }

    /// reference image resolve — slug / url / base64 → binary.
    /// 옛 TS `resolveReferenceImage` 1:1. 실패 시 `None` (caller 가 reference 무시).
    /// 일반 로직: 모든 입력 형태 동등 처리 (특정 도메인·확장자 hardcode X).
    async fn resolve_reference_image(
        &self,
        ref_input: Option<&ReferenceImageInput>,
    ) -> Option<ImageReferenceImage> {
        let r = ref_input?;

        // 1) base64 — data URI 또는 raw base64 (가장 빠름)
        if let Some(b64) = &r.base64 {
            // `data:image/png;base64,XXX` 매칭
            if let Some(rest) = b64.strip_prefix("data:") {
                if let Some(comma_idx) = rest.find(",") {
                    let header = &rest[..comma_idx];
                    let body = &rest[comma_idx + 1..];
                    if let Some(semi_idx) = header.find(";base64") {
                        let mime = header[..semi_idx].to_string();
                        if let Ok(binary) = base64::engine::general_purpose::STANDARD.decode(body) {
                            return Some(ImageReferenceImage {
                                binary,
                                content_type: mime,
                            });
                        }
                    }
                }
            }
            // raw base64 — content_type unknown → png 기본
            if let Ok(binary) = base64::engine::general_purpose::STANDARD.decode(b64) {
                return Some(ImageReferenceImage {
                    binary,
                    content_type: "image/png".to_string(),
                });
            }
        }

        // 2) slug — 미디어에서 직접 read
        if let Some(slug) = &r.slug {
            if let Ok(Some((binary, content_type, _))) = self.media.read(slug).await {
                return Some(ImageReferenceImage {
                    binary,
                    content_type,
                });
            }
            return None;
        }

        // 3) url — 미디어 URL 또는 외부 URL (https://)
        if let Some(url) = &r.url {
            // 미디어 URL 인지 먼저 검사 (parse_media_url) — slug 추출 후 read
            if let Some((_, slug, _)) = parse_media_url(url) {
                if let Ok(Some((binary, content_type, _))) = self.media.read(&slug).await {
                    return Some(ImageReferenceImage {
                        binary,
                        content_type,
                    });
                }
                return None;
            }
            // 외부 URL fetch
            if url.starts_with("http://") || url.starts_with("https://") {
                // SSRF 차단 — AI 제어 referenceImage.url 로 내부/사설/메타데이터 주소 타격 방지
                // (network_request 도구와 동일 가드. 콘텐츠 인젝션 위협모델 — [[reference_ai_access_security]])
                if let Some(reason) = crate::utils::net_guard::is_blocked_fetch_url(url) {
                    self.log_error(&format!(
                        "[MediaManager] referenceImage URL blocked (SSRF guard): {reason} — {url}"
                    ));
                    return None;
                }
                // Guarded client — redirect hops re-validated (302 → internal address bypassed
                // the initial-URL guard above). + size cap: AI-controlled URL could point at an
                // arbitrarily large body — stream chunks and abort past the cap (950MB server).
                const MAX_REFERENCE_IMAGE_BYTES: usize = 20 * 1024 * 1024;
                let client = crate::utils::net_guard::guarded_http_client();
                if let Ok(mut resp) = client.get(url).send().await {
                    if resp.status().is_success() {
                        if resp
                            .content_length()
                            .is_some_and(|len| len > MAX_REFERENCE_IMAGE_BYTES as u64)
                        {
                            self.log_error(&format!(
                                "[MediaManager] referenceImage too large (content-length > {MAX_REFERENCE_IMAGE_BYTES} bytes) — {url}"
                            ));
                            return None;
                        }
                        let content_type = resp
                            .headers()
                            .get("content-type")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("image/png")
                            .to_string();
                        let mut binary: Vec<u8> = Vec::new();
                        loop {
                            match resp.chunk().await {
                                Ok(Some(chunk)) => {
                                    if binary.len() + chunk.len() > MAX_REFERENCE_IMAGE_BYTES {
                                        self.log_error(&format!(
                                            "[MediaManager] referenceImage exceeded {MAX_REFERENCE_IMAGE_BYTES} bytes mid-stream — aborted: {url}"
                                        ));
                                        return None;
                                    }
                                    binary.extend_from_slice(&chunk);
                                }
                                Ok(None) => break,
                                // Truncated download must not pass as a complete image.
                                Err(_) => return None,
                            }
                        }
                        if !binary.is_empty() {
                            return Some(ImageReferenceImage {
                                binary,
                                content_type,
                            });
                        }
                    }
                }
            }
        }

        None
    }
}

fn format_to_string(format: &ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Webp => "webp",
        ImageFormat::Avif => "avif",
    }
}

// Tests 이관 — `infra/tests/media_manager_test.rs` (integration test).
// private fn 사용 test 만 inline 유지 — `parse_size_hint` / `parse_aspect_ratio` /
// `compute_crop_dims` / `parse_media_url` / `ext_from_content_type` (module-private fns).
#[cfg(test)]
mod tests {
    /// The audio gate mirrors the image gate: the declared type is a claim, the bytes decide.
    #[test]
    fn audio_magic_bytes_decide_the_extension() {
        assert_eq!(super::detect_audio_ext(b"MThd\x00\x00\x00\x06\x00\x01\x00\x02"), Some("mid"));
        assert_eq!(super::detect_audio_ext(b"RIFF\x24\x08\x00\x00WAVEfmt "), Some("wav"));
        assert_eq!(super::detect_audio_ext(b"OggS\x00\x02\x00\x00\x00\x00\x00\x00"), Some("ogg"));
        assert_eq!(super::detect_audio_ext(b"ID3\x04\x00\x00\x00\x00\x00\x00mp3"), Some("mp3"));
        assert_eq!(
            super::detect_audio_ext(b"\x00\x00\x00\x20ftypM4A \x00\x00\x00\x00"),
            Some("m4a")
        );
        // A PNG declared as audio is refused, not renamed.
        assert_eq!(super::detect_audio_ext(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0D"), None);
        assert!(super::is_audio_content_type("audio/mpeg"));
        assert!(super::is_audio_content_type("application/ogg"));
        assert!(!super::is_audio_content_type("image/png"));
    }

    /// The video gate: ftyp brand separates MP4 video from M4A audio, EBML is WebM,
    /// and a PNG declared as video is refused rather than renamed.
    #[test]
    fn video_magic_bytes_decide_the_extension() {
        assert_eq!(super::detect_video_ext(b"\x00\x00\x00\x20ftypisom\x00\x00\x02\x00"), Some("mp4"));
        assert_eq!(super::detect_video_ext(b"\x00\x00\x00\x20ftypavc1\x00\x00\x00\x00"), Some("mp4"));
        // QuickTime is its own container name, not MP4.
        assert_eq!(
            super::detect_video_ext(b"\x00\x00\x00\x14ftypqt  \x00\x00\x02\x00"),
            Some("mov")
        );
        // Audio-branded ftyp stays out of the video family.
        assert_eq!(super::detect_video_ext(b"\x00\x00\x00\x20ftypM4A \x00\x00\x00\x00"), None);
        assert_eq!(
            super::detect_video_ext(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0, 0, 0, 0, 0]),
            Some("webm")
        );
        assert_eq!(super::detect_video_ext(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0d"), None);
        assert!(super::is_video_content_type("video/mp4"));
        assert!(!super::is_video_content_type("audio/mp4"));
        // The opaque-upload door recognises a hinted .mp4 whose bytes agree.
        assert_eq!(
            super::ext_from_hint_for_opaque(
                Some("clip.mp4"),
                b"\x00\x00\x00\x20ftypisom\x00\x00\x02\x00"
            ),
            Some("mp4")
        );
    }

    // The document gate: PDF must open with %PDF, the ZIP-container family must be a ZIP —
    // and a declared PDF carrying a ZIP is refused (a claim cannot pick a lying extension).
    #[test]
    fn document_magic_bytes_guard_the_claim() {
        assert_eq!(super::document_ext_for_content_type("application/pdf"), Some("pdf"));
        assert_eq!(
            super::document_ext_for_content_type(
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            ),
            Some("pptx")
        );
        assert_eq!(super::document_ext_for_content_type("application/vnd.hancom.hwpx"), Some("hwpx"));
        assert_eq!(super::document_ext_for_content_type("text/markdown"), Some("md"));
        assert_eq!(super::document_ext_for_content_type("application/zip"), Some("zip"));
        assert_eq!(super::document_ext_for_content_type("text/html"), None);
        assert!(super::document_magic_ok("# 제목\n본문".as_bytes(), "md"));
        assert!(super::document_magic_ok(b"a,b\n1,2\n", "csv"));
        assert!(super::document_magic_ok(b"PK\x03\x04\x14\x00\x00\x00", "zip"));
        // Not text: a NUL, or bytes that do not decode.
        assert!(!super::document_magic_ok(b"abc\x00def", "txt"));
        assert!(!super::document_magic_ok(b"\xff\xfe\xfd\xfc", "md"));
        assert!(!super::document_magic_ok(b"plain words", "zip"));

        assert!(super::document_magic_ok(b"%PDF-1.7\n%\xe2\xe3", "pdf"));
        assert!(super::document_magic_ok(b"PK\x03\x04\x14\x00\x06\x00", "docx"));
        assert!(super::document_magic_ok(b"PK\x03\x04\x14\x00\x06\x00", "hwpx"));
        // Mismatches: ZIP claiming to be PDF, PDF claiming to be OOXML, junk claiming anything.
        assert!(!super::document_magic_ok(b"PK\x03\x04\x14\x00\x06\x00", "pdf"));
        assert!(!super::document_magic_ok(b"%PDF-1.7\n", "docx"));
        assert!(!super::document_magic_ok(b"hello world", "pdf"));
    }


    
    use super::*;

    #[test]
    fn parse_size_hint_recognizes_formats() {
        assert_eq!(parse_size_hint(None), (1024, 1024));
        assert_eq!(parse_size_hint(Some("1024x1024")), (1024, 1024));
        assert_eq!(parse_size_hint(Some("1536x1024")), (1536, 1024));
        assert_eq!(parse_size_hint(Some("512")), (512, 512));
        assert_eq!(parse_size_hint(Some("invalid")), (1024, 1024));
        assert_eq!(parse_size_hint(Some("")), (1024, 1024));
    }

    #[test]
    fn parse_aspect_ratio_recognizes_common() {
        assert_eq!(parse_aspect_ratio("16:9"), Some((16, 9)));
        assert_eq!(parse_aspect_ratio("1:1"), Some((1, 1)));
        assert_eq!(parse_aspect_ratio(" 4:5 "), Some((4, 5)));
        assert_eq!(parse_aspect_ratio("invalid"), None);
        assert_eq!(parse_aspect_ratio("0:9"), None);
        assert_eq!(parse_aspect_ratio("16:0"), None);
    }

    #[test]
    fn compute_crop_dims_landscape_to_square() {
        let (w, h) = compute_crop_dims(1024, 768, 1, 1);
        assert_eq!((w, h), (768, 768));
        let (w2, h2) = compute_crop_dims(768, 1024, 1, 1);
        assert_eq!((w2, h2), (768, 768));
    }

    #[test]
    fn parse_media_url_extracts_slug() {
        assert_eq!(
            parse_media_url("https://example.com/user/media/abc.png"),
            Some((MediaScope::User, "abc".to_string(), "png".to_string()))
        );
        assert_eq!(
            parse_media_url("/system/media/x.webp"),
            Some((MediaScope::System, "x".to_string(), "webp".to_string()))
        );
        assert_eq!(parse_media_url("https://example.com/image.png"), None);
    }

    #[test]
    fn opaque_mime_takes_the_hinted_ext_only_when_the_bytes_agree() {
        assert_eq!(
            super::ext_from_hint_for_opaque(Some("moonlight.mxl"), b"PK\x03\x04zip"),
            Some("mxl")
        );
        assert_eq!(
            super::ext_from_hint_for_opaque(Some("score.musicxml"), b"<?xml version"),
            Some("musicxml")
        );
        assert_eq!(
            super::ext_from_hint_for_opaque(Some("aloha.lrc"), "[00:39.39]oh~".as_bytes()),
            Some("lrc")
        );
        assert_eq!(
            super::ext_from_hint_for_opaque(Some("x.lrc"), b"plain text, no tag"),
            None
        );
        assert_eq!(super::ext_from_hint_for_opaque(Some("x.mxl"), b"<?xml"), None);
        assert_eq!(super::ext_from_hint_for_opaque(Some("x.exe"), b"MZ\x00"), None);
        assert_eq!(super::ext_from_hint_for_opaque(None, b"PK"), None);
    }

    #[test]
    fn ext_from_content_type_recognizes() {
        assert_eq!(ext_from_content_type("image/png"), "png");
        assert_eq!(ext_from_content_type("image/jpeg"), "jpg");
        assert_eq!(ext_from_content_type("image/webp"), "webp");
        assert_eq!(ext_from_content_type("image/avif"), "avif");
        assert_eq!(ext_from_content_type("application/octet-stream"), "png");
    }

    #[test]
    fn parse_format_recognizes() {
        // parse_format private 사용 sanity — 다른 형식 매핑 확인
        let _png = parse_format("png");
        let _webp = parse_format("webp");
    }
}

// SeoImageSettings PartialEq for tests
impl PartialEq for SeoImageSettings {
    fn eq(&self, other: &Self) -> bool {
        self.webp == other.webp
            && self.avif == other.avif
            && self.thumbnail == other.thumbnail
            && self.variants == other.variants
            && self.blurhash == other.blurhash
            && self.strip_exif == other.strip_exif
            && self.progressive == other.progressive
            && self.default_quality == other.default_quality
            && self.keep_original == other.keep_original
    }
}
