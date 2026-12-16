//! TtsAdapter — ITtsPort 구현. OpenAI(mp3) / Gemini(base64 WAV) provider TTS API 호출.
//! 키는 Vault(LLM `system:*:api-key` / image `*_API_KEY` 재사용 — 다중 이름 fallback). LC 오디오 생성.
//! 모델·요청/응답 포맷 = reference_tts_api_integration (2026-06-20 검색·확정).

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use firebat_core::ports::{ITtsPort, IVaultPort, InfraResult, TtsDirection, TtsLine, TtsRequest, TtsResult, TtsSpeaker, TtsWord};

/// The speech model when the settings name none.
const GEMINI_TTS_DEFAULT: &str = "gemini-3.8-flash-tts";

/// Speech models Google has retired (2026-12). They took direction inside the prompt; the request
/// this adapter writes carries it in `speechMetadata`, which they refuse. An install that still has
/// one of these names stored gets the default instead of an error on every call. Remove the list
/// once no settings hold them.
const GEMINI_TTS_RETIRED: [&str; 3] = [
    "gemini-3.1-flash-tts-preview",
    "gemini-2.5-flash-preview-tts",
    "gemini-2.5-pro-preview-tts",
];

/// The model that says when each word is spoken.
const GEMINI_TRANSCRIBE: &str = "gemini-transcribe-1";

pub struct TtsAdapter {
    vault: Arc<dyn IVaultPort>,
    client: reqwest::Client,
}

impl TtsAdapter {
    pub fn new(vault: Arc<dyn IVaultPort>) -> Self {
        Self {
            vault,
            client: reqwest::Client::new(),
        }
    }

    /// 후보 vault 키 중 첫 비-빈 시크릿 — LLM(`system:openai:api-key`) / image(`OPENAI_API_KEY`) 재사용.
    fn first_secret(&self, keys: &[&str]) -> Option<String> {
        for k in keys {
            if let Some(v) = self.vault.get_secret(k) {
                let v = v.trim().to_string();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }

    /// 설정·키에서 effective (provider, model) 해석. req.provider 비었을 때 + 도구의 캐시키/ext 산정에 사용.
    /// provider = 설정값(system:tts:provider) → 없으면 키 보유로 자동(gemini 우선) → 둘 다 없으면 openai.
    fn resolve_config(&self) -> (String, String) {
        let provider = self
            .first_secret(&["system:tts:provider"])
            .filter(|p| matches!(p.as_str(), "browser" | "openai" | "gemini"))
            .unwrap_or_else(|| {
                // 설정 없으면 키 보유로 자동: gemini → openai → 키 0 이면 browser(클라 Web Speech) fallback.
                if self
                    .first_secret(&["system:gemini:api-key", "GEMINI_API_KEY"])
                    .is_some()
                {
                    "gemini".to_string()
                } else if self
                    .first_secret(&["system:openai:api-key", "OPENAI_API_KEY"])
                    .is_some()
                {
                    "openai".to_string()
                } else {
                    "browser".to_string()
                }
            });
        let model = self
            .first_secret(&["system:tts:model"])
            .filter(|m| !GEMINI_TTS_RETIRED.contains(&m.as_str()))
            .unwrap_or_else(|| {
                match provider.as_str() {
                    "gemini" => GEMINI_TTS_DEFAULT.to_string(),
                    _ => "gpt-4o-mini-tts".to_string(),
                }
            });
        (provider, model)
    }

    /// provider·성별 보이스 목록 — gender 주입 시 그 성별, 없으면 전체. 화자별 voice 미지정 시 자동배정.
    fn voices_for_gender(provider: &str, gender: Option<&str>) -> &'static [&'static str] {
        let female = gender.map(Self::is_female);
        match (provider, female) {
            // 큐레이션 = 스타일 확실히 다른 보이스(설정 picker 와 일치). 억양은 style 프롬프트로 미국식.
            ("gemini", Some(true)) => &["Kore", "Leda", "Aoede", "Sulafat"],
            ("gemini", Some(false)) => &["Puck", "Charon", "Fenrir", "Orus"],
            ("gemini", None) => &[
                "Kore", "Puck", "Leda", "Charon", "Aoede", "Fenrir", "Sulafat", "Orus",
            ],
            (_, Some(true)) => &["nova", "shimmer", "coral"],
            (_, Some(false)) => &["onyx", "echo", "ash"],
            (_, None) => &["alloy", "echo", "fable", "onyx", "nova", "shimmer"],
        }
    }

    /// 단일 화자의 보이스를 정한다.
    ///
    /// ⭐ **이름을 댔으면 그대로 간다.** 어댑터는 그 이름이 유효한지 판정하지 않는다 — 어느 이름이
    /// 있는지 아는 것은 provider 고, 여기 목록은 provider 의 카탈로그가 아니라 **아무도 이름을 안
    /// 댔을 때 우리가 고르는 기본**이다. 그 둘을 한 목록으로 겸하면 제품이 쓰려는 이름마다
    /// 여기 한 줄을 더하고 러스트를 배포해야 한다 — 선언으로 고칠 수 있어야 할 것이 코어에 갇힌다.
    /// 틀린 이름은 provider 가 거부하며 자기 목록을 말한다. 그게 최신이고 우리 목록은 아니다.
    ///
    /// 이름이 없을 때만 우리가 고른다 — 설정(`system:tts:voice`), 없으면 첫 보이스. 설정에는
    /// 목록 검사가 남는다: provider 를 바꾸면 저장된 값이 **다른 provider 의 이름**일 수 있고,
    /// 그건 부르는 쪽의 뜻이 아니라 남아 있던 값이다.
    fn resolve_voice(&self, provider: &str, requested: &str) -> String {
        let want = requested.trim();
        if !want.is_empty() {
            return want.to_string();
        }
        let list = Self::voices_for_gender(provider, None);
        self.first_secret(&["system:tts:voice"])
            .filter(|v| list.iter().any(|c| c.eq_ignore_ascii_case(v)))
            .unwrap_or_else(|| list[0].to_string())
    }

    /// gender 문자열 → 여성 여부(영/한). 미상이면 남성 취급(false).
    fn is_female(g: &str) -> bool {
        let l = g.to_lowercase();
        l.contains("female") || l.contains("woman") || l.contains("girl") || l.contains('여')
    }

    /// 화자명에서 성별 신호 추론 — gender 미주입 시 fallback. 명확한 성별어(Woman/Man/여자/남자 등)
    /// 있을 때만 Some, 고유명(Lisa·Daniel 등 신호 없음)은 None(혼합 목록 유지 = 회귀 0).
    /// female 어가 male 어를 포함("female"⊃"male", "woman"⊃"man")하므로 female 먼저 판정.
    fn gender_from_name(name: &str) -> Option<bool> {
        let l = name.to_lowercase();
        if l.contains("female") || l.contains("woman") || l.contains("girl") || l.contains("lady") || l.contains('여') {
            Some(true)
        } else if l.contains("male") || l.contains("man") || l.contains("boy") || l.contains('남') {
            Some(false)
        } else {
            None
        }
    }

    /// OpenAI /v1/audio/speech 1회 — 단일 voice mp3. style → instructions(말투/억양).
    async fn openai_one(
        &self,
        key: &str,
        model: &str,
        input: &str,
        voice: &str,
        direction: &str,
        wav: bool,
    ) -> InfraResult<Vec<u8>> {
        let mut body = serde_json::json!({
            "model": model,
            "input": input,
            "voice": voice,
            "response_format": if wav { "wav" } else { "mp3" },
        });
        // OpenAI 는 지시를 실을 칸이 따로 있다. 같은 조립물을 그 칸에 넣는다 — 모양을 아는
        // 것은 어댑터 하나뿐이어야 하고, 부르는 쪽은 provider 를 몰라야 한다.
        if !direction.trim().is_empty() {
            body["instructions"] = serde_json::Value::String(direction.trim().to_string());
        }
        let resp = self
            .client
            .post("https://api.openai.com/v1/audio/speech")
            .header("Authorization", format!("Bearer {key}"))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("OpenAI TTS 요청 실패: {e}"))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let t = resp.text().await.unwrap_or_default();
            return Err(format!("OpenAI TTS {st}: {t}"));
        }
        Ok(resp
            .bytes()
            .await
            .map_err(|e| format!("OpenAI TTS 본문 읽기: {e}"))?
            .to_vec())
    }

    async fn openai(&self, req: &TtsRequest) -> InfraResult<TtsResult> {
        let key = self
            .first_secret(&["system:openai:api-key", "OPENAI_API_KEY"])
            .ok_or("OpenAI API 키 미설정 (설정에서 등록 필요)")?;
        // OpenAI = 단일 voice. 멀티스피커는 화자별 voice 로 줄별 생성 후 mp3 byte-concat
        // (같은 model/format 라 플레이어가 연속 재생). 단일 화자면 통째 1회.
        let audio = if req.speakers.is_empty() {
            self.openai_one(&key, &req.model, &req.text, &req.voice,
                            &director_block(&req.direction, None), req.wav)
                .await?
        } else {
            let mut out: Vec<u8> = Vec::new();
            for line in req.text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let (spk, utter) = line
                    .split_once(':')
                    .map(|(a, b)| (a.trim(), b.trim()))
                    .unwrap_or(("", line));
                let sp = req
                    .speakers
                    .iter()
                    .find(|s| s.speaker.eq_ignore_ascii_case(spk));
                let voice = sp.map(|s| s.voice.as_str()).unwrap_or(req.voice.as_str());
                let block = director_block(&req.direction,
                                           sp.and_then(|s| s.performance.as_deref()));
                let utter = if utter.is_empty() { line } else { utter };
                // Always mp3 here: raw WAV segments cannot be byte-concatenated (each carries its
                // own header). The wav flag is a single-voice contract (the sing pipeline).
                let mp3 = self.openai_one(&key, &req.model, utter, voice, &block, false).await?;
                out.extend_from_slice(&mp3);
            }
            if out.is_empty() {
                return Err("TTS 합성할 대사가 없습니다".to_string());
            }
            out
        };
        Ok(TtsResult {
            audio,
            content_type: "audio/mpeg".to_string(),
            ext: "mp3".to_string(),
            lines: Vec::new(),
        })
    }

    async fn gemini(&self, req: &TtsRequest) -> InfraResult<TtsResult> {
        let key = self
            .first_secret(&["system:gemini:api-key", "GEMINI_API_KEY"])
            .ok_or("Gemini API 키 미설정 (설정에서 등록 필요)")?;
        let (parts, speech) = gemini_request(req);
        let body = tts_body(parts, speech);
        let resp = self
            .client
            .post(tts_url(&req.model))
            .header("x-goog-api-key", &key)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Gemini TTS 요청 실패: {e}"))?;
        if !resp.status().is_success() {
            let st = resp.status();
            let t = resp.text().await.unwrap_or_default();
            return Err(format!("Gemini TTS {st}: {t}"));
        }
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Gemini TTS 응답 파싱: {e}"))?;
        let (b64, mime, srate, chans) = find_audio(&json).ok_or_else(|| {
            format!(
                "Gemini TTS 응답에 오디오 블록 없음: {}",
                json.to_string().chars().take(300).collect::<String>()
            )
        })?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("Gemini audio decode: {e}"))?;
        tracing::info!(target: "tts", mime = %mime, model = %req.model, bytes = bytes.len(),
                       "Gemini TTS audio block");
        Ok(TtsResult {
            audio: plain_wav(bytes, mime, srate, chans),
            content_type: "audio/wav".to_string(),
            ext: "wav".to_string(),
            lines: Vec::new(),
        })
    }

    /// Gemini per-turn parallel synthesis — 3명+ 대화(native multispeaker 는 정확히 2명만 허용). 턴별 단일-스피커
    /// 호출(같은 화자=같은 voiceName=목소리·성별 일관 → "답을 남자가" 식 swap 불가)을 병렬(buffered 6)로
    /// 발사 후 순서대로 concat(턴 사이 0.4s 무음 = signal_align 이 턴 경계로 검출). wall-time ≈ 1콜.
    /// 화자 무제한(G-TELP 다자 대화) + 턴 경계 정확.
    async fn gemini_per_turn(&self, req: &TtsRequest) -> InfraResult<TtsResult> {
        use futures_util::StreamExt;
        let key = self
            .first_secret(&["system:gemini:api-key", "GEMINI_API_KEY"])
            .ok_or("Gemini API 키 미설정 (설정에서 등록 필요)")?;
        // Each turn is its own request in its speaker's voice: (voice, [(text, style)]).
        let turns: Vec<(String, Vec<(String, String)>)> = script_turns(&req.text, &req.speakers)
            .into_iter()
            .map(|(i, text)| {
                let sp = &req.speakers[i];
                (sp.voice.clone(), styled_runs(&req.direction, Some(sp), &text))
            })
            .collect();
        if turns.is_empty() {
            return Err("per-turn: 빈 스크립트".to_string());
        }
        let n_turns = turns.len();
        let model = req.model.clone();
        // into_iter(owned) + body 를 async 안에서 — 빌린 &tuple 로 인한 HRTB(FnOnce) 회피.
        let futs = turns.into_iter().map(|(voice, runs)| {
            let client = self.client.clone();
            let key = key.clone();
            let model = model.clone();
            async move {
                // A refused request is retried once without its direction: a plain reading beats
                // no audio, and it is the style text that trips the filter, not the words.
                let mut use_style = runs.iter().any(|(_, style)| !style.is_empty());
                let mut last_err = String::new();
                for attempt in 0..3u32 {
                    if attempt > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                    let parts: Vec<serde_json::Value> = runs
                        .iter()
                        .map(|(text, style)| {
                            speech_part(text, if use_style { style.as_str() } else { "" }, None)
                        })
                        .collect();
                    let body = tts_body(parts, speech_config(&[(voice.clone(), None)]));
                    let resp = match client
                        .post(tts_url(&model))
                        .header("x-goog-api-key", &key)
                        .header("Content-Type", "application/json")
                        .json(&body)
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            last_err = format!("요청 {e}");
                            continue;
                        }
                    };
                    if !resp.status().is_success() {
                        let st = resp.status();
                        let t = resp.text().await.unwrap_or_default();
                        last_err = format!("{st}: {}", t.chars().take(160).collect::<String>());
                        continue;
                    }
                    let json: serde_json::Value = match resp.json().await {
                        Ok(j) => j,
                        Err(e) => {
                            last_err = format!("파싱 {e}");
                            continue;
                        }
                    };
                    if let Some((b64, mime, srate, chans)) = find_audio(&json) {
                        match base64::engine::general_purpose::STANDARD.decode(b64) {
                            // The samples alone — every turn arrives as a whole WAV, and a header
                            // left between two turns is heard as a click.
                            Ok(bytes) => match wav_pcm(&plain_wav(bytes, mime, srate, chans)) {
                                Some(got) => return Ok::<(Vec<u8>, u32), String>(got),
                                None => {
                                    last_err = format!("unreadable audio ({mime})");
                                    continue;
                                }
                            },
                            Err(e) => {
                                last_err = format!("디코드 {e}");
                                continue;
                            }
                        }
                    }
                    // candidates 없는 차단(promptFeedback.blockReason) 식별.
                    let blocked = json["promptFeedback"]["blockReason"].is_string();
                    let fr = json["candidates"][0]["finishReason"]
                        .as_str()
                        .or_else(|| json["promptFeedback"]["blockReason"].as_str())
                        .unwrap_or("none");
                    last_err = format!("오디오 없음(reason={fr})");
                    if blocked {
                        if use_style {
                            use_style = false;
                            continue;
                        }
                        break; // 평문도 차단 = deterministic, 중단
                    }
                }
                Err(format!("Gemini per-turn 실패: {last_err}"))
            }
        });
        // buffered(8) = 사실상 전부 동시 발사(보통 대화 ≤8턴 = 뿅뿅뿅, wall-time ≈ 1콜). 캡은 병적 다턴
        // (30턴 모놀로그 등)서만 작동. 흘린 콜은 위 retry 가 줍는다 = 빠르고 robust. 순서 보존.
        let results: Vec<Result<(Vec<u8>, u32), String>> =
            futures_util::stream::iter(futs).buffered(8).collect().await;
        let mut rate = 24000u32;
        let mut all: Vec<u8> = Vec::new();
        for (i, r) in results.into_iter().enumerate() {
            let (pcm, r_rate) = r?;
            if i == 0 {
                rate = r_rate;
            } else {
                // 턴 사이 0.4s 무음 — signal_align 이 턴 경계로 검출(≥250ms gate).
                let gap_samples = (rate as usize) * 4 / 10;
                all.extend(std::iter::repeat(0u8).take(gap_samples * 2));
            }
            all.extend_from_slice(&pcm);
        }
        tracing::info!(target: "tts", turns = n_turns, rate = rate, "Gemini per-turn parallel synthesis");
        Ok(TtsResult {
            audio: pcm_to_wav(&all, rate, 1, 16),
            content_type: "audio/wav".to_string(),
            ext: "wav".to_string(),
            lines: Vec::new(),
        })
    }

    /// When each word of the script is spoken. Best effort: an empty result leaves the player to
    /// estimate from text length.
    async fn align(&self, audio: &[u8], content_type: &str, req: &TtsRequest) -> Vec<TtsLine> {
        // 스크립트를 줄(turn) 단위로 — "Name: utterance" 면 speaker/utterance 분리.
        let parsed: Vec<(Option<String>, String)> = req
            .text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .map(|l| {
                if !req.speakers.is_empty() {
                    if let Some((a, b)) = l.split_once(':') {
                        let spk = a.trim();
                        if req.speakers.iter().any(|s| s.speaker.eq_ignore_ascii_case(spk)) {
                            return (Some(spk.to_string()), b.trim().to_string());
                        }
                    }
                }
                (None, l.to_string())
            })
            .filter(|(_, t)| !t.is_empty())
            .collect();
        if parsed.is_empty() {
            return Vec::new();
        }
        // Who listens for the word times (`system:tts:align_provider`): empty = auto, Gemini when it has
        // a key; 'gemini' / 'openai' = that one; 'local' = nobody, the signal alone.
        let provider = self
            .first_secret(&["system:tts:align_provider"])
            .unwrap_or_default();
        let heard = match provider.as_str() {
            "local" => None,
            "openai" => Some(self.whisper_words(audio, content_type).await),
            _ if self.first_secret(&["system:gemini:api-key", "GEMINI_API_KEY"]).is_none() => None,
            _ => Some(self.gemini_words(audio, content_type).await),
        };
        match heard {
            Some(Ok(words)) => {
                let total = wav_duration_secs(audio, content_type);
                if let Some(mut lines) = words_onto_script(&parsed, &words, total) {
                    if let Some(sound) = listen(audio, content_type) {
                        settle_on_pauses(&mut lines, &sound);
                    }
                    return lines;
                }
                tracing::warn!(target: "tts", heard = words.len(), "the transcript does not follow the script; timing words from the signal");
            }
            Some(Err(e)) => {
                tracing::warn!(target: "tts", error = %e, "word times unavailable; timing words from the signal");
            }
            None => {}
        }
        // The signal alone: a pause says where a line starts (within 0.1 s), while the words inside a
        // line are shared out by syllables — about half of those are off by more than 0.3 s (2026-12-17,
        // 241 words). It reads WAV only.
        if let Some(lines) = signal_align(audio, content_type, &parsed) {
            return lines;
        }
        // mp3 on auto — OpenAI made the sound, so its key is there.
        if provider.is_empty() || provider == "auto" {
            if let Ok(words) = self.whisper_words(audio, content_type).await {
                return words_onto_script(&parsed, &words, None).unwrap_or_default();
            }
        }
        Vec::new()
    }

    /// `align` for a piece that starts `offset` seconds into the whole.
    async fn align_at(&self, offset: f64, audio: Vec<u8>, content_type: String, req: TtsRequest) -> Vec<TtsLine> {
        let mut lines = self.align(&audio, &content_type, &req).await;
        for line in lines.iter_mut() {
            line.start += offset;
            line.end += offset;
            for w in line.words.iter_mut() {
                w.start += offset;
                w.end += offset;
            }
        }
        lines
    }

    /// OpenAI Whisper — `/v1/audio/transcriptions` verbose_json + word 타임스탬프(정밀).
    async fn whisper_words(&self, audio: &[u8], content_type: &str) -> InfraResult<Vec<TtsWord>> {
        let key = self
            .first_secret(&["system:openai:api-key", "OPENAI_API_KEY"])
            .ok_or("OpenAI 키 없음")?;
        let ext = if content_type.contains("wav") { "wav" } else { "mp3" };
        let part = reqwest::multipart::Part::bytes(audio.to_vec())
            .file_name(format!("audio.{ext}"))
            .mime_str(content_type)
            .map_err(|e| format!("whisper part: {e}"))?;
        let form = reqwest::multipart::Form::new()
            .text("model", "whisper-1")
            .text("response_format", "verbose_json")
            .text("timestamp_granularities[]", "word")
            .part("file", part);
        let resp = self
            .client
            .post("https://api.openai.com/v1/audio/transcriptions")
            .header("Authorization", format!("Bearer {key}"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("whisper 요청: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("whisper {}", resp.status()));
        }
        let json: serde_json::Value = resp.json().await.map_err(|e| format!("whisper 파싱: {e}"))?;
        Ok(json["words"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|w| {
                        Some(TtsWord {
                            word: w.get("word")?.as_str()?.trim().to_string(),
                            start: w.get("start")?.as_f64()?,
                            end: w.get("end")?.as_f64().unwrap_or(0.0),
                        })
                    })
                    .filter(|w| !w.word.is_empty())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Word times from Gemini's transcription model. It answers with a time for every word it hears, to
    /// 0.04 s, mixed Korean and English included; the speech models give none (2026-12-17). Asking a
    /// general model to write the times down, as this once did, drifted by seconds.
    async fn gemini_words(&self, audio: &[u8], content_type: &str) -> InfraResult<Vec<TtsWord>> {
        let key = self
            .first_secret(&["system:gemini:api-key", "GEMINI_API_KEY"])
            .ok_or("Gemini 키 없음")?;
        // Written out by hand: through a JSON value, a long recording would sit in memory three times.
        let mut body = String::with_capacity(audio.len() / 3 * 4 + 256);
        body.push_str(r#"{"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":""#);
        body.push_str(if content_type.contains("wav") { "audio/wav" } else { "audio/mpeg" });
        body.push_str(r#"","data":""#);
        base64::engine::general_purpose::STANDARD.encode_string(audio, &mut body);
        body.push_str(
            r#""}}]}],"generationConfig":{"audioTranscriptionConfig":{"wordTimestamp":true}}}"#,
        );
        let resp = self
            .client
            .post(format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{GEMINI_TRANSCRIBE}:generateContent"
            ))
            .header("x-goog-api-key", &key)
            .header("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(90)) // four minutes of sound took four seconds
            .body(body)
            .send()
            .await
            .map_err(|e| format!("gemini STT 요청: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("gemini STT {status}: {}", text.chars().take(160).collect::<String>()));
        }
        let json: serde_json::Value = resp.json().await.map_err(|e| format!("gemini STT 파싱: {e}"))?;
        Ok(transcribed_words(&json))
    }
}

/// The timed words of a Gemini transcription, in order. A long recording comes back in many parts.
fn transcribed_words(json: &serde_json::Value) -> Vec<TtsWord> {
    // "12.480s". A time that is left out is zero — the sound starts on that word.
    let secs = |v: &serde_json::Value| -> f64 {
        v.as_str().and_then(|t| t.trim_end_matches('s').parse().ok()).unwrap_or(0.0)
    };
    json["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["audioTranscription"]["words"].as_array())
        .flatten()
        .filter_map(|w| {
            let word = w["word"].as_str()?.trim().to_string();
            let start = secs(&w["startOffset"]);
            (!word.is_empty()).then(|| TtsWord { word, start, end: secs(&w["endOffset"]).max(start) })
        })
        .collect()
}

/// "(A)" → "A. " at line starts (optionally after a "Speaker:" prefix) — see the call site in
/// `synthesize` for why. A-E only, line-anchored, so prose collisions are practically nil
/// (and a line-leading "(a)" IS a marker anyway).
fn normalize_choice_markers(text: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?m)^([^\n():]{0,40}:\s*)?\(([A-Ea-e])\)\s*").unwrap()
    });
    re.replace_all(text, |c: &regex::Captures| {
        format!("{}{}. ", c.get(1).map(|m| m.as_str()).unwrap_or(""), &c[2])
    })
    .into_owned()
}

#[async_trait]
impl ITtsPort for TtsAdapter {
    fn effective_config(&self) -> (String, String) {
        self.resolve_config()
    }

    fn effective_voice(&self, requested: &str) -> String {
        let (provider, _model) = self.resolve_config();
        self.resolve_voice(&provider, requested)
    }

    async fn synthesize(&self, req: &TtsRequest) -> InfraResult<TtsResult> {
        // provider/model 비었으면 설정·키에서 해석. 화자/단일 voice 미지정 시 provider 기본 보이스 자동배정.
        let mut req = req.clone();
        // Choice markers "(A)" at an utterance start are visual exam labels that voice models
        // read inconsistently (실측 2026-07-13: TOEIC part-2 보기 (A)/(B)/(C) 가 될 때도 안 될
        // 때도 — provider 가 주석으로 해석해 skip). Deterministic: rewrite to "A." for synthesis
        // (LRC parsing uses the same normalized text = alignment stays consistent); the
        // on-screen script keeps its parentheses (display = the component's own prop).
        req.text = normalize_choice_markers(&req.text);
        if req.provider.is_empty() || req.model.is_empty() {
            let (p, m) = self.resolve_config();
            if req.provider.is_empty() {
                req.provider = p;
            }
            if req.model.is_empty() {
                req.model = m;
            }
        }
        if req.speakers.is_empty() {
            req.voice = self.resolve_voice(&req.provider, &req.voice);
        } else {
            // 화자별 voice 자동배정 — 성별(AI 주입) 기반 + 같은 성별끼리 다른 보이스.
            // 스크립트 해시로 시작 offset → 문제(스크립트)마다 보이스가 달라져 "다양한 스피커 연습"
            // (토익/학습용 의도). 같은 스크립트 = 같은 배정(캐시 일관). 같은 성별 화자끼린 distinct.
            let seed = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                req.text.hash(&mut h);
                h.finish() as usize
            };
            let mut gcount: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for sp in req.speakers.iter_mut() {
                if !sp.voice.is_empty() {
                    continue;
                }
                // gender 우선순위: AI 주입값 → (없으면) 화자명 성별어 추론 → (그것도 없으면) None(혼합).
                // "Woman"/"Man" 처럼 이름이 곧 성별인데 gender 미주입이면 남자 보이스가 걸리던 버그 차단.
                let eff_gender: Option<String> = match sp.gender.as_deref() {
                    Some(g) if !g.trim().is_empty() => Some(g.to_string()),
                    _ => Self::gender_from_name(&sp.speaker)
                        .map(|f| if f { "female".to_string() } else { "male".to_string() }),
                };
                let list = Self::voices_for_gender(&req.provider, eff_gender.as_deref());
                let i = gcount
                    .entry(eff_gender.clone().unwrap_or_default())
                    .or_insert(0);
                sp.voice = list[(seed + *i) % list.len()].to_string();
                *i += 1;
            }
        }
        // Pause 마커("[pause: N]" 단독 줄) — 그 지점에 N초 무음(시험 문항 사이 마킹 시간·받아쓰기 간격 등).
        // 화자 수·provider 무관하게 동작하려면 합성 단계서 세그먼트 분할이 정공(native gemini 는 한 콜이라
        // concat 지점이 없음). gemini(WAV) = 세그먼트별 합성+정렬 → 무음 PCM 끼워 concat → 타임스탬프 offset.
        let segments = split_pause_segments(&req.text);
        if req.provider == "gemini" && segments.len() > 1 && segments.iter().any(|s| s.1 > 0.0) {
            let mut combined: Vec<u8> = Vec::new();
            let mut rate = 24000u32;
            let mut waiting = Vec::new();
            let mut offset = 0.0f64;
            for (seg_text, pause_after) in &segments {
                if !seg_text.trim().is_empty() {
                    let mut sub = req.clone();
                    sub.text = seg_text.clone();
                    let mut spoken = sub.clone(); // 합성 입력 = 라벨 낭독형(괄호 제거) + 화자 접두 정규화.
                    spoken.text = prep_synth_text(seg_text, &req.speakers);
                    let seg = if spoken.speakers.len() > 2 {
                        self.gemini_per_turn(&spoken).await?
                    } else {
                        self.gemini(&spoken).await?
                    };
                    if let Some((pcm, r)) = wav_pcm(&seg.audio) {
                        rate = r;
                        if req.align {
                            // Each segment on its own — the long silences between them would mislead
                            // the signal.
                            waiting.push(self.align_at(offset, seg.audio, seg.content_type, sub));
                        }
                        offset += pcm.len() as f64 / (rate as f64 * 2.0); // mono 16bit
                        combined.extend_from_slice(&pcm);
                    }
                }
                if *pause_after > 0.0 {
                    combined.extend(std::iter::repeat(0u8).take((rate as f64 * *pause_after) as usize * 2));
                    offset += *pause_after;
                }
            }
            use futures_util::StreamExt;
            let lines: Vec<Vec<TtsLine>> = futures_util::stream::iter(waiting).buffered(6).collect().await;
            return Ok(TtsResult {
                audio: pcm_to_wav(&combined, rate, 1, 16),
                content_type: "audio/wav".to_string(),
                ext: "wav".to_string(),
                lines: lines.into_iter().flatten().collect(),
            });
        }
        // pause 없음 또는 openai(mp3 — 무음 PCM 삽입 불가) — 마커 제거(낭독 방지) 후 단일 합성.
        req.text = segments
            .into_iter()
            .map(|s| s.0)
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        // 합성 입력만 라벨 낭독 가능 형태로(괄호 제거) + 화자 접두 정규화(미선언 화자 줄=안내멘트 등을 첫 화자로
        // → native 가 빼먹지 않음) — 표시·LRC 는 원본(req.text) 유지(align 은 req 로 호출).
        let mut spoken = req.clone();
        spoken.text = prep_synth_text(&req.text, &req.speakers);
        let mut result = match spoken.provider.as_str() {
            "openai" => self.openai(&spoken).await?,
            // Gemini native multispeaker = 정확히 2명만 → 3명+ 면 per-turn 병렬 합성(화자 무제한·성별 일관).
            "gemini" if spoken.speakers.len() > 2 => self.gemini_per_turn(&spoken).await?,
            "gemini" => self.gemini(&spoken).await?,
            other => return Err(format!("알 수 없는 TTS provider: {other}")),
        };
        // LRC 정렬 — 합성된 오디오를 STT(타임스탬프)로 전사 → 단어별 시각. best-effort: 실패 시 빈 lines
        // (컴포넌트가 글자수 비례 추정으로 graceful fallback). 정독 노래방 fill·단어 클릭 seek 의 소스.
        // 샘플 미리듣기(align=false)는 짧은 문장이라 정렬 불필요(STT 콜 낭비 회피).
        if req.align {
            result.lines = self.align(&result.audio, &result.content_type, &req).await;
        }
        Ok(result)
    }
}

/// WAV 길이(초) — 헤더 byte_rate(28..32) 로 data 길이 나눔. LRC sanity gate 용(mp3 는 None → 검사 skip,
/// Whisper 정밀이라 무관). 헤더가 RIFF/WAVE 면만.
fn wav_duration_secs(audio: &[u8], content_type: &str) -> Option<f64> {
    if !content_type.contains("wav") || audio.len() < 44 || &audio[0..4] != b"RIFF" {
        return None;
    }
    let byte_rate = u32::from_le_bytes([audio[28], audio[29], audio[30], audio[31]]) as f64;
    if byte_rate <= 0.0 {
        return None;
    }
    Some((audio.len() as f64 - 44.0) / byte_rate)
}

/// 단어 음절 수(모음 그룹 추정) — char 길이보다 발화 길이에 비례. 축약형(It's/let's)=1음절이라 짧게 잡힘.
fn syllables(word: &str) -> usize {
    // Digits speak as full words — "9:45"→"nine forty-five", "2024"→"twenty twenty-four".
    // The old alphabetic-only filter collapsed number/time/price tokens to weight 1, so the
    // fill rushed past exactly the tokens LC scripts are dense with (times, prices, dates).
    // First-order: ≈1 spoken syllable per digit.
    // A Hangul letter is a syllable; left out, every Korean word weighed the same, long or short.
    let digits = word.chars().filter(|c| c.is_ascii_digit() || ('가'..='힣').contains(c)).count();
    let w: String = word.to_lowercase().chars().filter(|c| c.is_ascii_alphabetic()).collect();
    if w.is_empty() {
        return digits.max(1);
    }
    let mut n = 0usize;
    let mut prev_v = false;
    for c in w.chars() {
        let v = matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
        if v && !prev_v {
            n += 1;
        }
        prev_v = v;
    }
    if w.ends_with('e') && n > 1 {
        n -= 1; // silent trailing e
    }
    // Spelled-out acronyms — all-caps token spoken letter-by-letter ("CEO"=see-ee-oh=3,
    // "HR"=2, "HTML"=4) ≈1 syllable per letter. Heuristic: ≤3 letters always spelled;
    // 4 letters spelled only without vowels (NASA/AIDS-like vowel acronyms speak as words).
    let alpha: Vec<char> = word.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    if !alpha.is_empty()
        && alpha.len() <= 4
        && alpha.iter().all(|c| c.is_ascii_uppercase())
        && (alpha.len() <= 3 || !w.chars().any(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')))
    {
        n = n.max(alpha.len());
    }
    (n + digits).max(1)
}

/// Closed-class function words — spoken reduced/unstressed, materially shorter than content
/// words of equal syllable count (standard English phonetics — a closed set, not case tuning).
fn is_function_word(w: &str) -> bool {
    matches!(
        w,
        "a" | "an" | "the" | "of" | "to" | "in" | "on" | "at" | "for" | "and" | "or" | "but"
            | "is" | "are" | "was" | "were" | "be" | "been" | "am" | "do" | "does" | "did"
            | "has" | "have" | "had" | "will" | "would" | "can" | "could" | "shall" | "should"
            | "may" | "might" | "must" | "it" | "its" | "as" | "by" | "with" | "from" | "that"
            | "this" | "so" | "if" | "than" | "then" | "i" | "he" | "she" | "we" | "you" | "they"
    )
}

/// 단어 발화시간 근사 = 음절 + 0.5×자음수. 음절-only 는 자음클러스터 단어("trends" 1음절 5자음·
/// "client"·"year-over-year")를 과소평가해 fill 이 빨리 지나간다 → 자음(articulation 시간) 반영.
/// 기능어(관사·전치사·조동사 등 닫힌 집합)는 약형(reduced)으로 짧게 발화 → ×0.6 —
/// "the"(옛 2.0)가 content 단음절과 동급으로 과대평가돼 앵커 사이 보간이 밀리던 것.
fn word_weight(w: &str) -> f64 {
    let s = syllables(w) as f64;
    let cons = w
        .chars()
        .filter(|c| {
            let lc = c.to_ascii_lowercase();
            lc.is_ascii_alphabetic() && !matches!(lc, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
        })
        .count() as f64;
    let base = s + 0.5 * cons;
    let clean: String = w
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    if is_function_word(&clean) {
        base * 0.6
    } else {
        base
    }
}

/// 줄 가중치 = 음절(발화시간) + 문장부호 쉼(쉼표·세미콜론·콜론 ×2, 줄 안 마침표/물음표/느낌표 ×3).
/// 음절만으론 *발화 시간*만 재고 문장부호가 만드는 *쉼*은 못 잡아, 쉼표 많은 줄이 음절보다 길게 발화되는데도
/// 짧게 추정돼 경계가 일찍 잡혔다(under-allocated). 쉼 시간을 음절-등가로 더해 경계 위치 추정을 실제에 맞춘다.
fn line_weight(text: &str) -> f64 {
    let syl: f64 = text.split_whitespace().map(|w| syllables(w) as f64).sum();
    let commas = text.matches(',').count() + text.matches(';').count() + text.matches(':').count();
    // 줄 안(끝 제외) 문장끝 — '.'/'?'/'!' 바로 뒤가 공백인 경우(ASCII 단일바이트라 UTF-8 안전).
    let bytes = text.as_bytes();
    let mut inner_ends = 0usize;
    for i in 0..bytes.len() {
        if matches!(bytes[i], b'.' | b'?' | b'!') && bytes.get(i + 1).is_some_and(|b| b.is_ascii_whitespace()) {
            inner_ends += 1;
        }
    }
    (syl + commas as f64 * 2.0 + inner_ends as f64 * 3.0).max(1.0)
}

/// 연음 그룹 분할 — punctuation(.,;:?!) 으로 끝나는 단어 뒤에서 끊음. per-group 단어 분배용.
fn split_word_groups(text: &str) -> Vec<Vec<&str>> {
    let mut groups: Vec<Vec<&str>> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for w in text.split_whitespace() {
        cur.push(w);
        if w
            .chars()
            .last()
            .map(|ch| matches!(ch, '.' | ',' | ';' | ':' | '?' | '!'))
            .unwrap_or(false)
        {
            groups.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    groups
}

/// [a,b] 에서 무음(gaps) 뺀 발화 구간들 — speech-time 매핑용(무음 건너뛰기).
fn subtract_gaps(a: f64, b: f64, gaps: &[(f64, f64, f64, f64)]) -> Vec<(f64, f64)> {
    let mut segs = Vec::new();
    let mut cur = a;
    for g in gaps {
        let (gs, ge) = (g.0, g.1);
        if ge <= a || gs >= b {
            continue;
        }
        let gs = gs.max(a);
        let ge = ge.min(b);
        if gs > cur {
            segs.push((cur, gs));
        }
        cur = cur.max(ge);
    }
    if cur < b {
        segs.push((cur, b));
    }
    segs
}

/// speech-fraction(0..1) → 실제 시각(무음 구간 건너뜀).
fn seg_frac_to_time(frac: f64, segs: &[(f64, f64)], total: f64) -> f64 {
    let target = frac.clamp(0.0, 1.0) * total;
    let mut acc = 0.0;
    for &(a, b) in segs {
        let d = b - a;
        if acc + d >= target {
            return a + (target - acc);
        }
        acc += d;
    }
    segs.last().map(|s| s.1).unwrap_or(0.0)
}

/// coarse-to-fine 문장 경계 — 큰 pause(≥2s, 답안 pause 등)를 하드 앵커로 박아 블록 분할 후, 각 블록
/// 안에서만 local expected(speech-time 누적가중) + prominence(쉼 길이) snap. 옛 wall-clock 누적비례는
/// 큰 무음이 뒤에 몰리면 앞 줄(긴 Directions 등)을 과배정 → cascade 로 전 줄 어긋났다. 앵커가 기준을
/// 리셋하고 speech-time 이 무음 분포 왜곡을 제거. 큰 pause 없으면(일반 대화) 단일 블록 = 옛 동작과 등가.
fn coarse_to_fine_lines(
    parsed: &[(Option<String>, String)],
    cand: &[(f64, f64, f64, f64)],
    gaps: &[(f64, f64, f64, f64)],
    onset0: f64,
    offset: f64,
) -> (Vec<f64>, Vec<f64>) {
    let n = parsed.len();
    let nb = n - 1;
    let big_thr = 2.0_f64;
    let wt: Vec<f64> = parsed.iter().map(|(_, t)| line_weight(t)).collect();
    let totw: f64 = wt.iter().sum::<f64>().max(1.0);
    let gsegs = subtract_gaps(onset0, offset, gaps);
    let gsp = gsegs.iter().map(|(a, b)| b - a).sum::<f64>().max(1e-3);
    let mut cum: Vec<f64> = Vec::with_capacity(nb);
    let mut acc = 0.0;
    for s in wt.iter().take(nb) {
        acc += *s;
        cum.push(acc);
    }
    let exp: Vec<f64> = cum.iter().map(|ck| seg_frac_to_time(ck / totw, &gsegs, gsp)).collect();
    // 큰 pause → 가장 가까운 기대 경계 idx 에 단조 배정(하드 앵커).
    let mut anchor: Vec<Option<(f64, f64, f64, f64)>> = vec![None; nb];
    let mut lo = 0usize;
    for bg in cand.iter().filter(|g| g.2 >= big_thr) {
        let mut best: Option<usize> = None;
        let mut bd = f64::INFINITY;
        for k in lo..nb {
            let d = (exp[k] - bg.0).abs();
            if d < bd {
                bd = d;
                best = Some(k);
            }
        }
        match best {
            Some(k) => {
                anchor[k] = Some(*bg);
                lo = k + 1;
            }
            None => break,
        }
    }
    let mut chosen: Vec<Option<(f64, f64, f64, f64)>> = anchor.clone();
    let mut iter_pts: Vec<usize> = (0..nb).filter(|&k| anchor[k].is_some()).collect();
    iter_pts.push(nb);
    let mut prev_idx: isize = -1;
    let mut prev_time = onset0;
    for &ak in &iter_pts {
        let p_ = (prev_idx + 1) as usize;
        let q_isize = ak as isize - 1;
        let r = if ak < nb { anchor[ak].unwrap().0 } else { offset };
        let l = prev_time;
        if (p_ as isize) <= q_isize {
            let q_ = q_isize as usize;
            let nbk = q_ - p_ + 1;
            let local: Vec<(f64, f64, f64, f64)> = cand
                .iter()
                .filter(|g| g.0 > l + 0.02 && g.1 < r - 0.02 && g.2 < big_thr)
                .cloned()
                .collect();
            let lsegs = subtract_gaps(l, r, gaps);
            let lsp = lsegs.iter().map(|(a, b)| b - a).sum::<f64>().max(1e-3);
            let lw: Vec<f64> = (p_..=q_ + 1).map(|i| wt[i]).collect();
            let ltot: f64 = lw.iter().sum::<f64>().max(1.0);
            let mut lacc = 0.0;
            let mut lexp: Vec<f64> = Vec::with_capacity(nbk);
            for s in lw.iter().take(nbk) {
                lacc += *s;
                lexp.push(seg_frac_to_time(lacc / ltot, &lsegs, lsp));
            }
            if local.len() >= nbk && nbk > 0 {
                // 경계 선택 = **측정만**. 쉼이 충분하면 가장 긴 nbk 개를 뽑아 시간순으로 배치한다.
                // 기대시각(음절가중)은 쓰지 않는다 — 쉼 길이는 잰 값이고 기대시각은 추정이라, 잴 수
                // 있는 걸 두고 추정에 맞출 이유가 없다.
                //
                // 왜 바꿨나(실측 2026-07-27 TOEIC Part 1): 라벨 낭독형 오디오("A." … "The woman is …")는
                // **줄마다 쉼이 2개**(라벨 뒤·문장 뒤)라 후보가 줄 수의 2배가 된다. 옛 점수
                // `-|t-exp| + 2.0·dur` 는 앞의 긴 안내문(16초)이 기대시각을 ~1.2s 뒤로 밀어 진짜 문장
                // 경계(0.90s, 거리 1.35)가 다음 줄 라벨 뒤 쉼(0.70s, 거리 0.15)에게 0.45 vs 1.25 로 졌다.
                // → 그 줄이 1.2초 늘어나 단어가 전부 뒤로 밀리고 노래방 fill 이 발화보다 늦었다.
                // 실측 쉼: 1.27 / 0.98 / 0.95 / 0.90(진짜 경계) vs 0.70 / 0.65 / 0.65 / 0.60(라벨 뒤).
                // 긴 것 4개 = 진짜 경계 4개와 정확히 일치.
                //
                // **전역**으로 뽑는 게 핵심 — 경계마다 그리디로 고르면 앞 경계가 뒤쪽 큰 쉼을 먼저
                // 집어가 뒤가 밀린다(위 실측에서 B|C 가 C|D 쉼을 가져가는 오배정).
                let mut by_dur: Vec<usize> = (0..local.len()).collect();
                by_dur.sort_by(|&a, &b| {
                    local[b].2.partial_cmp(&local[a].2).unwrap_or(std::cmp::Ordering::Equal)
                });
                by_dur.truncate(nbk);
                by_dur.sort_unstable(); // 시간순(= local 이 이미 시간순이라 인덱스 순) 배치
                for (bi, &ci) in by_dur.iter().enumerate() {
                    chosen[p_ + bi] = Some(local[ci]);
                }
            } else {
                for bi in 0..nbk {
                    let t = lexp[bi];
                    chosen[p_ + bi] = Some((t, t, 0.0, 0.0));
                }
            }
        }
        prev_idx = ak as isize;
        prev_time = if ak < nb { anchor[ak].unwrap().1 } else { offset };
    }
    let mut st = vec![onset0];
    let mut en = Vec::new();
    for g in &chosen {
        let g = g.unwrap_or((onset0, onset0, 0.0, 0.0));
        st.push(g.1);
        en.push(g.0);
    }
    en.push(offset);
    (st, en)
}

/// What the waveform alone says: where it is quiet, and where the speech begins and ends (seconds).
struct Sound {
    /// Silences between the first and the last sound — (start, end, length, lowest energy).
    gaps: Vec<(f64, f64, f64, f64)>,
    onset: f64,
    offset: f64,
    /// The energy under which a frame counts as quiet.
    thr: f64,
}

/// Reads a 16-bit WAV in 5 ms frames. `None` for anything else.
fn listen(audio: &[u8], content_type: &str) -> Option<Sound> {
    if !content_type.contains("wav") || audio.len() < 46 || &audio[0..4] != b"RIFF" {
        return None;
    }
    let channels = u16::from_le_bytes([audio[22], audio[23]]).max(1) as usize;
    let rate = u32::from_le_bytes([audio[24], audio[25], audio[26], audio[27]]) as usize;
    let bits = u16::from_le_bytes([audio[34], audio[35]]);
    if bits != 16 || rate == 0 {
        return None;
    }
    let data = &audio[44..];
    let frame_bytes = channels * 2;
    let nsamp = data.len() / frame_bytes;
    if nsamp < rate / 2 {
        return None; // 0.5초 미만 = 의미 없음
    }
    // mono mean-abs amplitude per 5ms frame
    let fr = (rate / 200).max(1);
    let total = nsamp as f64 / rate as f64;
    let fsec = fr as f64 / rate as f64;
    let mut env: Vec<f64> = Vec::with_capacity(nsamp / fr + 1);
    let mut k = 0usize;
    while k + fr <= nsamp {
        let mut s: i64 = 0;
        for i in k..k + fr {
            let mut acc = 0i32;
            for c in 0..channels {
                let o = i * frame_bytes + c * 2;
                acc += i16::from_le_bytes([data[o], data[o + 1]]) as i32;
            }
            s += (acc / channels as i32).unsigned_abs() as i64;
        }
        env.push(s as f64 / fr as f64);
        k += fr;
    }
    if env.is_empty() {
        return None;
    }
    let mx = env.iter().cloned().fold(0.0_f64, f64::max);
    if mx <= 0.0 {
        return None;
    }
    let thr = mx * 0.06;
    // interior silence gaps (양 끝 무음 제외) — (start_s, end_s, dur, minenv).
    // minenv(쉼 바닥 에너지) = 깊이: 진짜 쉼(마침표·쉼표·문장)은 에너지 0 근처(깊음), 파열음/자음군은 얕음.
    let mut gaps: Vec<(f64, f64, f64, f64)> = Vec::new();
    let mut i = 0usize;
    while i < env.len() {
        if env[i] < thr {
            let a = i;
            let mut mn = env[i];
            while i < env.len() && env[i] < thr {
                if env[i] < mn {
                    mn = env[i];
                }
                i += 1;
            }
            if a > 0 && i < env.len() {
                gaps.push((a as f64 * fsec, i as f64 * fsec, (i - a) as f64 * fsec, mn));
            }
        } else {
            i += 1;
        }
    }
    let onset0 = env
        .iter()
        .position(|&v| v >= thr)
        .map(|p| p as f64 * fsec)
        .unwrap_or(0.0);
    let offset = env
        .iter()
        .rposition(|&v| v >= thr)
        .map(|p| (p + 1) as f64 * fsec)
        .unwrap_or(total);
    Some(Sound { gaps, onset: onset0, offset, thr })
}

/// 순수 신호 정렬 (STT·API 0) — WAV 에너지에서 문장 쉼을 검출해 문장 앵커(실측 발화 재개 지점)를 잡고,
/// 문장 안은 음절가중으로 단어를 분배(노래방 fill). 우리 LC 오디오(TTS 생성 WAV)의 정답 — 측정상 문장 경계
/// 검출은 깨끗(top N-1 긴 쉼, 6/6)하고 char 추정보다 정확하며, 단어는 연결발화라 무음 분리가 불가(4/7)해서
/// 음절 분배가 정공. WAV·16bit 아니면(mp3 등) None → 상위에서 Whisper/추정 폴백.
fn signal_align(
    audio: &[u8],
    content_type: &str,
    parsed: &[(Option<String>, String)],
) -> Option<Vec<TtsLine>> {
    let Sound { gaps, onset: onset0, offset, thr } = listen(audio, content_type)?;
    let nsent = parsed.len();
    // 문장 앵커 = 줄 가중치(음절+문장부호 쉼) 누적 "기대 시각"에 가장 가까운 실제 쉼으로 단조 snap. 부족하면 추정.
    let (starts, ends): (Vec<f64>, Vec<f64>) = if nsent <= 1 {
        (vec![onset0], vec![offset])
    } else {
        // 후보 쉼(≥250ms), 시간순.
        let mut cand: Vec<(f64, f64, f64, f64)> = gaps.iter().filter(|g| g.2 >= 0.25).cloned().collect();
        cand.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        if cand.len() >= nsent - 1 {
            // coarse-to-fine: 큰 pause(≥2s)를 하드 앵커로 박아 블록 분할 → 블록 안에서만 local expected
            // (speech-time 누적가중) + prominence(쉼 길이) snap. 옛 wall-clock 누적비례는 답안 pause 같은
            // 큰 무음이 뒤에 몰리면 앞 줄(긴 Directions 등)을 과배정 → cascade. speech-time + 앵커가 차단.
            // 큰 pause 없는 일반 대화 = 단일 블록 = 옛 동작과 등가(회귀 0, Henderson 검증).
            coarse_to_fine_lines(parsed, &cand, &gaps, onset0, offset)
        } else {
            // 쉼 부족 → 줄 가중치(음절+문장부호 쉼) 추정 문장 경계(char 보다 정확).
            let lens: Vec<f64> = parsed.iter().map(|(_, t)| line_weight(t)).collect();
            let tot: f64 = lens.iter().sum::<f64>().max(1.0);
            let span = (offset - onset0).max(0.1);
            let mut st = Vec::new();
            let mut en = Vec::new();
            let mut acc = 0.0;
            for l in &lens {
                st.push(onset0 + acc / tot * span);
                acc += l;
                en.push(onset0 + acc / tot * span);
            }
            (st, en)
        }
    };
    // 문장 안 단어 분배 — thought group(원어민이 한 호흡에 묶어 발음하는 단위) 인식.
    // 문장 span 안 미세 쉼(≥125ms, 단어내 파열음 노이즈·짧은 쉼 제외)을 검출 → 발화(speech) 구간만 음절-균등,
    // 쉼 구간엔 단어 0 → fill 이 그 thought-group 경계에서 멈췄다 다음 그룹으로 이어짐(연음그룹 단위 동기).
    let mut out: Vec<TtsLine> = Vec::with_capacity(nsent);
    for (idx, (speaker, text)) in parsed.iter().enumerate() {
        let s0 = starts.get(idx).copied().unwrap_or(onset0);
        let s1 = ends.get(idx).copied().unwrap_or(offset).max(s0 + 0.05);
        // position-based 연음 분배 (사용자 설계): punctuation 이 쉼 위치를 *지정* → 그 위치 근처 *깊은 쉼*을
        // 신호로 *확인*(스크립트 연결) → 확인된 쉼이 세그먼트 경계 → 각 그룹(연결 단어)을 제 세그먼트 시간에
        // 음절 분배. 옛 줄전체 분배는 그룹 첫 단어가 쉼 *전*부터 시작("A." 뒤 쉬는데 "On"이 칠해짐)했는데
        // 그룹↔세그먼트 1:1 로 차단. punctuation 이 권위(항상 그룹 단위), 신호는 위치만 정밀화 = 폴백 없음.
        let words: Vec<&str> = text.split_whitespace().collect();
        let groups = split_word_groups(text);
        let span = (s1 - s0).max(1e-3);
        // 확인용 깊은 쉼(짧아도 OK; depth 로 진짜 쉼만 — 비-punctuation·파열음 closure 무시).
        let deep: Vec<(f64, f64)> = gaps
            .iter()
            .filter(|g| g.0 > s0 + 0.02 && g.1 < s1 - 0.02 && g.3 < thr * 0.07 && g.2 >= 0.05)
            .map(|g| (g.0, g.1))
            .collect();
        let gsyl: Vec<f64> = groups
            .iter()
            .map(|g| g.iter().map(|w| syllables(w) as f64).sum::<f64>())
            .collect();
        let totsyl: f64 = gsyl.iter().sum::<f64>().max(1.0);
        // 그룹 경계(음절 누적 기대위치) → 가장 긴 깊은 쉼에 snap(±0.6s·단조). 없으면 추정위치(쉼 없음).
        // 그룹 경계 기대시각(음절 누적 비례) 사전 계산 — 최근접 배정의 기준.
        let n_bnd = groups.len().saturating_sub(1);
        let mut exps: Vec<f64> = Vec::with_capacity(n_bnd);
        {
            let mut cum = 0.0;
            for gi in 0..n_bnd {
                cum += gsyl[gi];
                exps.push(s0 + cum / totsyl * span);
            }
        }
        // 최근접 1:1 배정 — 각 경계는 자기 기대시각에 가장 가까운 깊은 쉼을 취하되, **그 쉼이 다른
        // 경계에 더 가까우면(=이웃 것) 취하지 않고 비례추정으로 둔다.** 옛 greedy-forward + 가장-긴-쉼
        // 은 짧은 인접 그룹("Sure, | Tom. | I heard") 에서 앞 경계가 뒤 경계의 쉼을 채가 → 앞 그룹이
        // 뒷 그룹 오디오까지 뻗고 가운데 그룹 붕괴 → fill 밀림(현재 단어는 비고 앞뒤가 채워짐)이 발생.
        let mut seg_starts: Vec<f64> = vec![s0];
        let mut seg_ends: Vec<f64> = Vec::new();
        let mut prev_end = s0;
        let mut used = vec![false; deep.len()];
        for gi in 0..n_bnd {
            let exp = exps[gi];
            // prev_end 이후 미사용 깊은 쉼 중 exp 에 가장 가까운 것(±0.6s).
            let mut best: Option<usize> = None;
            let mut bd = 0.6;
            for ci in 0..deep.len() {
                if used[ci] || deep[ci].0 < prev_end {
                    continue;
                }
                let d = (deep[ci].0 - exp).abs();
                if d < bd {
                    bd = d;
                    best = Some(ci);
                }
            }
            // 이 쉼의 최근접 경계가 gi 일 때만 취득(이웃 경계 것 훔침 방지).
            let claim = best.is_some_and(|ci| {
                let g = deep[ci].0;
                exps.iter().enumerate().all(|(gj, &e)| {
                    gj == gi || (e - g).abs() >= (exps[gi] - g).abs()
                })
            });
            match best {
                Some(ci) if claim => {
                    used[ci] = true;
                    seg_ends.push(deep[ci].0);
                    seg_starts.push(deep[ci].1);
                    prev_end = deep[ci].1;
                }
                _ => {
                    // 비례추정 fallback — 단, 앞 그룹이 깊은 쉼을 claim 해 prev_end 를 밀었으면 그
                    // 추정치가 prev_end 뒤로 갈 수 있다 → clamp 로 단조 보장(뒤 그룹이 앞 그룹보다 이른
                    // 시각으로 역행 = fill 겹침 방지).
                    let e = exp.max(prev_end);
                    seg_ends.push(e);
                    seg_starts.push(e);
                    prev_end = e;
                }
            }
        }
        seg_ends.push(s1);
        // 각 그룹 안 단어 분배 — word_weight 기대위치를 미세 쉼(depth<thr×0.12, ≥40ms)에 snap(앵커).
        // 미세 쉼 있는 단어경계는 거기 고정(재동기), 없으면 기대위치 → 긴 연결 그룹의 누적 드리프트 차단
        // (계층: 문장→연음그룹→단어경계 미세쉼). 미세쉼 없는 짧은 그룹은 순수 word_weight(영향 0).
        let mut wl: Vec<TtsWord> = Vec::with_capacity(words.len());
        for (gi, group) in groups.iter().enumerate() {
            let ga = seg_starts[gi];
            let gb = seg_ends[gi].max(ga + 0.05);
            let micro: Vec<(f64, f64)> = gaps
                .iter()
                .filter(|g| g.0 > ga + 0.02 && g.1 < gb - 0.02 && g.3 < thr * 0.12 && g.2 >= 0.04)
                .map(|g| (g.0, g.1))
                .collect();
            let ww: Vec<f64> = group.iter().map(|w| word_weight(w)).collect();
            let totw: f64 = ww.iter().sum::<f64>().max(1.0);
            let gspan = (gb - ga).max(1e-3);
            // 그룹 내 단어 경계 기대시각(word_weight 누적).
            let n_wb = group.len().saturating_sub(1);
            let mut wexps: Vec<f64> = Vec::with_capacity(n_wb);
            {
                let mut wc = 0.0;
                for k in 0..n_wb {
                    wc += ww[k];
                    wexps.push(ga + wc / totw * gspan);
                }
            }
            // 최근접 1:1 + 이웃 경계 미세쉼 훔침 방지 — 그룹 경계 배정과 동일 방식(밀림 차단).
            let mut w_starts: Vec<f64> = vec![ga];
            let mut w_ends: Vec<f64> = Vec::new();
            let mut wprev = ga;
            let mut wused = vec![false; micro.len()];
            for k in 0..n_wb {
                let exp = wexps[k];
                let mut best: Option<usize> = None;
                let mut bd = 0.15;
                for ci in 0..micro.len() {
                    if wused[ci] || micro[ci].0 < wprev {
                        continue;
                    }
                    let d = (micro[ci].0 - exp).abs();
                    if d < bd {
                        bd = d;
                        best = Some(ci);
                    }
                }
                let claim = best.is_some_and(|ci| {
                    let g = micro[ci].0;
                    wexps
                        .iter()
                        .enumerate()
                        .all(|(kj, &e)| kj == k || (e - g).abs() >= (wexps[k] - g).abs())
                });
                match best {
                    Some(ci) if claim => {
                        wused[ci] = true;
                        w_ends.push(micro[ci].0);
                        w_starts.push(micro[ci].1);
                        wprev = micro[ci].1;
                    }
                    _ => {
                        // 그룹 경계와 동일 — 앞 단어가 미세 쉼을 claim 했으면 추정치를 wprev 이상으로
                        // clamp(단어 타임스탬프 단조 보장).
                        let e = exp.max(wprev);
                        w_ends.push(e);
                        w_starts.push(e);
                        wprev = e;
                    }
                }
            }
            w_ends.push(gb);
            for (k, w) in group.iter().enumerate() {
                let ws = w_starts[k];
                let we = w_ends[k].max(ws + 0.02);
                wl.push(TtsWord {
                    word: (*w).to_string(),
                    start: ws,
                    end: we,
                });
            }
        }
        out.push(TtsLine {
            speaker: speaker.clone(),
            text: text.clone(),
            start: s0,
            end: s1,
            words: wl,
        });
    }
    Some(out)
}

/// Puts the times of the words a transcriber heard onto the words of the script.
///
/// The script stays what it is — only times are taken, so a misheard word never reaches the page. The
/// two are matched letter by letter, because a transcriber spaces Korean its own way and writes "9:30"
/// where the script says it in words. A script word it wrote differently takes the time left between
/// its neighbours. `None` when the two do not read as the same text.
fn words_onto_script(
    parsed: &[(Option<String>, String)],
    heard: &[TtsWord],
    total: Option<f64>,
) -> Option<Vec<TtsLine>> {
    fn letters(w: &str) -> Vec<char> {
        w.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
    }
    let words: Vec<&str> = parsed.iter().flat_map(|(_, t)| t.split_whitespace()).collect();
    // Letters of the script, and where each word's run of them begins.
    let mut script: Vec<char> = Vec::new();
    let mut from: Vec<usize> = Vec::with_capacity(words.len() + 1);
    for w in &words {
        from.push(script.len());
        script.extend(letters(w));
    }
    from.push(script.len());
    // Letters that were heard, and the heard word each belongs to.
    let mut sound: Vec<char> = Vec::new();
    let mut of: Vec<usize> = Vec::new();
    let mut span: Vec<(usize, usize)> = Vec::with_capacity(heard.len());
    for (i, w) in heard.iter().enumerate() {
        let begin = sound.len();
        sound.extend(letters(&w.word));
        of.resize(sound.len(), i);
        span.push((begin, sound.len()));
    }
    let pairs = match_letters(&script, &sound)?;

    // A letter sits at its share of the word it was heard in.
    let at = |j: usize, edge: usize| -> f64 {
        let (w, (b, e)) = (&heard[of[j]], span[of[j]]);
        w.start + (w.end - w.start) * (j + edge - b) as f64 / (e - b) as f64
    };
    // First and last heard letter of every script word that was heard as written.
    let found: Vec<Option<(usize, usize)>> = from
        .windows(2)
        .map(|r| {
            let run = &pairs[r[0]..r[1]];
            let same = run.iter().filter(|p| p.is_some_and(|(_, same)| same)).count();
            let mut hit = run.iter().flatten().map(|p| p.0);
            let first = hit.next()?;
            (same * 2 >= run.len()).then(|| (first, hit.last().unwrap_or(first)))
        })
        .collect();
    let spoken = from.windows(2).filter(|r| r[1] > r[0]).count();
    let known = found.iter().flatten().count();
    if known == 0 || known * 10 < spoken * 6 {
        return None;
    }
    let last = heard.last().map(|w| w.end).unwrap_or(0.0);
    if total.is_some_and(|t| last > t * 1.15 + 0.5) {
        return None;
    }

    // Letters beside a word that no other word claimed belong to it, up to the edge of the heard word.
    let mut times: Vec<Option<(f64, f64)>> = vec![None; words.len()];
    let order: Vec<usize> = (0..words.len()).filter(|&i| found[i].is_some()).collect();
    for (k, &i) in order.iter().enumerate() {
        let (a, b) = found[i]?;
        let before = if k > 0 { found[order[k - 1]]?.1 + 1 } else { 0 };
        let after = match order.get(k + 1) {
            Some(&n) => found[n]?.0,
            None => sound.len(),
        };
        let a = span[of[a]].0.max(before);
        let b = span[of[b]].1.min(after).max(a + 1) - 1;
        times[i] = Some((at(a, 0), at(b, 1)));
    }
    // Words that were not heard as written share the time between their neighbours.
    let mut i = 0;
    while i < words.len() {
        if times[i].is_some() {
            i += 1;
            continue;
        }
        let end = (i..words.len()).find(|&k| times[k].is_some()).unwrap_or(words.len());
        let mut begin_at = if i > 0 { times[i - 1]?.1 } else { heard.first()?.start };
        let end_at = times.get(end).copied().flatten().map_or(last, |t| t.0).max(begin_at);
        // No room for them: a word that was not heard at all is inside the stretched time of the one
        // before it, so the two are shared out together.
        if i > 0 && end_at - begin_at < 0.1 * (end - i) as f64 {
            i -= 1;
            begin_at = times[i]?.0;
        }
        let weight: f64 = words[i..end].iter().map(|w| word_weight(w)).sum();
        let mut t = begin_at;
        for k in i..end {
            let next = t + (end_at - begin_at) * word_weight(words[k]) / weight;
            times[k] = Some((t, next));
            t = next;
        }
        i = end;
    }

    let mut timed = words.iter().zip(times);
    let mut out: Vec<TtsLine> = Vec::with_capacity(parsed.len());
    let mut now = 0.0_f64;
    for (speaker, text) in parsed {
        let mut line: Vec<TtsWord> = Vec::new();
        for _ in text.split_whitespace() {
            let (word, time) = timed.next()?;
            let (start, end) = time?;
            let start = start.max(now);
            let end = end.max(start + 0.02);
            now = start;
            line.push(TtsWord { word: word.to_string(), start, end });
        }
        out.push(TtsLine {
            speaker: speaker.clone(),
            text: text.clone(),
            start: line.first()?.start,
            end: line.last()?.end,
            words: line,
        });
    }
    Some(out)
}

/// Moves the words beside a silence onto it. A transcriber knows which word it heard but is loose about
/// the moment — up to 0.2 s early after a pause; the waveform has the moment and no words.
fn settle_on_pauses(lines: &mut [TtsLine], sound: &Sound) {
    let mut words: Vec<&mut TtsWord> = lines.iter_mut().flat_map(|l| l.words.iter_mut()).collect();
    let pauses = sound.gaps.iter().filter(|g| g.2 >= 0.12).map(|g| (g.0, g.1));
    for (quiet, back) in std::iter::once((0.0, sound.onset)).chain(pauses) {
        // A short quiet can be the closure of a consonant ("book"): the word under way before it is
        // not waiting for it to end, nor is the word that comes a little after it its first sound.
        let late = if back - quiet >= 0.2 { 0.15 } else { 0.05 };
        let near = |w: &TtsWord| w.start > quiet - 0.05 && (-0.3..=late).contains(&(w.start - back));
        let Some(k) = (0..words.len())
            .filter(|&k| near(&words[k]))
            .min_by(|&x, &y| (words[x].start - back).abs().total_cmp(&(words[y].start - back).abs()))
        else {
            continue;
        };
        words[k].start = back;
        words[k].end = words[k].end.max(back + 0.02);
        if k > 0 {
            let before = &mut words[k - 1];
            before.end = before.end.min(quiet).max(before.start + 0.02);
        }
    }
    for l in lines {
        if let (Some(first), Some(last)) = (l.words.first(), l.words.last()) {
            (l.start, l.end) = (first.start, last.end);
        }
    }
}

/// Lines two spellings of one text up, letter against letter: for every letter of `a`, the letter of `b`
/// beside it and whether they are the same. `None` when there is nothing to compare.
///
/// The comparison keeps to a band around the diagonal, so ten minutes of speech costs megabytes, not
/// hundreds. Where a transcript lost more than the band holds, the match comes out poor and the caller
/// drops it.
fn match_letters(a: &[char], b: &[char]) -> Option<Vec<Option<(usize, bool)>>> {
    const REACH: usize = 400;
    const WIDTH: usize = REACH * 2 + 1;
    const LOST: i32 = i32::MIN / 2;
    let (n, m) = (a.len(), b.len());
    // Four times as long is another text — and would run off the band.
    if n == 0 || m == 0 || n > m * 4 || m > n * 4 {
        return None;
    }
    // Letters that agree count for more beside others that do: alone, the "t" of "at" sits as well on
    // the "t" of "thirty" two words on.
    let same = |i: usize, j: usize| i < n && j < m && a[i] == b[j];
    let beside = |i: usize, j: usize| -> i32 {
        if !same(i, j) {
            return -1;
        }
        2 + i32::from(i > 0 && j > 0 && same(i - 1, j - 1)) + i32::from(same(i + 1, j + 1))
    };
    let low = |i: usize| (i * m / n).saturating_sub(REACH);
    let high = |i: usize| (i * m / n + REACH).min(m);
    // 0 = side by side, 1 = a letter of `a` alone, 2 = a letter of `b` alone.
    let mut step = vec![2u8; (n + 1) * WIDTH];
    let mut prev = vec![LOST; WIDTH];
    for j in low(0)..=high(0) {
        prev[j - low(0)] = -(j as i32);
    }
    for i in 1..=n {
        let (lo, plo, phi) = (low(i), low(i - 1), high(i - 1));
        let above = |j: usize| if j >= plo && j <= phi { prev[j - plo] } else { LOST };
        let mut row = vec![LOST; WIDTH];
        for j in lo..=high(i) {
            let side = if j > 0 { above(j - 1) + beside(i - 1, j - 1) } else { LOST };
            let alone = above(j) - 1;
            let skip = if j > lo { row[j - lo - 1] - 1 } else { LOST };
            let best = side.max(alone).max(skip);
            row[j - lo] = best;
            step[i * WIDTH + j - lo] = if best == side { 0 } else if best == alone { 1 } else { 2 };
        }
        prev = row;
    }
    let mut out = vec![None; n];
    let (mut i, mut j) = (n, m);
    while i > 0 {
        match step[i * WIDTH + j - low(i)] {
            0 => {
                i -= 1;
                j -= 1;
                out[i] = Some((j, a[i] == b[j]));
            }
            1 => i -= 1,
            _ => j -= 1,
        }
    }
    Some(out)
}

/// The model goes in the PATH here, which is the shape this adapter was built against
/// and the shape it is back on (2026-09-17, by the operator's call). The interactions
/// endpoint answered too; what it bought was a `language` slot beside the voice, and
/// that slot is gone again with it — the product that asked for it now declares in its
/// director's notes that one narrator reads both languages, so a second place saying
/// the same thing was a second place to drift.
fn tts_url(model: &str) -> String {
    format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent")
}

/// The four direction slots as one document — what OpenAI takes in `instructions`.
///
/// 빈 칸은 안 싣는다 — 빈 머리글자는 모델에게 답할 수 없는 질문이다.
fn director_block(d: &TtsDirection, extra: Option<&str>) -> String {
    let mut out = String::new();
    let mut put = |head: &str, body: &str| {
        let body = body.trim();
        if !body.is_empty() {
            out.push_str(head);
            out.push_str("\n");
            out.push_str(body);
            out.push_str("\n\n");
        }
    };
    put("## AUDIO PROFILE", d.profile.as_deref().unwrap_or(""));
    put("## THE SCENE", d.scene.as_deref().unwrap_or(""));
    // 화자별 지시는 공통 지시 **아래**에 붙는다 — 같은 머리글자 안이라 둘이 한 사람의 연기다.
    let perf = match (d.performance.as_deref(), extra) {
        (Some(a), Some(b)) if !b.trim().is_empty() => format!("{a}\n{b}"),
        (Some(a), _) => a.to_string(),
        (None, Some(b)) => b.to_string(),
        (None, None) => String::new(),
    };
    put("### DIRECTOR'S NOTES", &perf);
    put("### SAMPLE CONTEXT", d.context.as_deref().unwrap_or(""));
    out
}

/// The four direction slots as Gemini's `speechMetadata.style`.
///
/// The direction has a field of its own beside the words, so nothing in it can be read aloud — twice
/// it was, while it travelled in the prompt above the script (2026-08-30, 2026-09-16). A lone
/// performance note goes as it is ("cheerful, a little brisk"); with more slots each says its name.
fn style_text(d: &TtsDirection, speaker: Option<&str>, tag: &str) -> String {
    let perf = [d.performance.as_deref().unwrap_or(""), speaker.unwrap_or(""), tag]
        .iter()
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    let slots: Vec<(&str, &str)> = [
        ("Audio profile", d.profile.as_deref().unwrap_or("").trim()),
        ("Scene", d.scene.as_deref().unwrap_or("").trim()),
        ("Performance", perf.as_str()),
        ("Context", d.context.as_deref().unwrap_or("").trim()),
    ]
    .into_iter()
    .filter(|(_, body)| !body.is_empty())
    .collect();
    if slots.len() == 1 && slots[0].0 == "Performance" {
        return slots[0].1.to_string();
    }
    slots
        .iter()
        .map(|(head, body)| format!("{head}: {body}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The sounds and pauses the vendor's prompting guide lists as inline tags.
const INLINE_SOUNDS: [&str; 38] = [
    "argh", "breath", "heavy breath", "exhales", "cackle", "cheer", "chuckle", "chuckles", "cough",
    "cry", "gasp", "giggle", "groan", "growl", "grunt", "grr", "hiss", "laugh", "laughter", "moan",
    "pant", "pff", "phew", "scream", "shout", "shriek", "sigh", "sighs", "sneeze", "snicker",
    "snort", "sob", "throat-clearing", "tsk", "whimper", "whispers", "whispering", "yawn",
];

fn inline_sound(name: &str) -> Option<&'static str> {
    if name.ends_with("pause") {
        return Some(if name.contains("long") { "long pause" } else { "short pause" });
    }
    INLINE_SOUNDS
        .iter()
        .copied()
        .find(|s| *s == name || name.strip_suffix('s') == Some(*s))
}

/// An English tag in square or angle brackets. Three letters at least, so an answer label like
/// "[A]" stays a word.
fn tag_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"[\[<]([A-Za-z][A-Za-z -]{2,38})[\]>]").unwrap())
}

fn has_words(text: &str) -> bool {
    tag_re().replace_all(text, "").chars().any(char::is_alphanumeric)
}

/// Script → (text, delivery) runs.
///
/// A sound stays where it is, written the way the model performs it: `<sigh>`. Any other tag names
/// a way of speaking, and the model sometimes reads those out instead of obeying them (measured
/// 2026-12-17: `[very fast]` was spoken, `<excited>` in one take of two) — so it leaves the text and
/// becomes the style of the words after it, to the end of their line. A tag alone on a line is for
/// the next line.
fn split_delivery(text: &str) -> Vec<(String, String)> {
    fn push(out: &mut Vec<(String, String)>, cur: &mut String, tag: &str) {
        let run = cur.trim();
        if has_words(run) || (out.is_empty() && !run.is_empty()) {
            out.push((run.to_string(), tag.to_string()));
        } else if let (Some(last), false) = (out.last_mut(), run.is_empty()) {
            last.0.push(' ');
            last.0.push_str(run);
        }
        cur.clear();
    }
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur = String::new();
    let mut tag = String::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some(m) = tag_re().captures(rest) {
            let (from, to) = m.get(0).map(|w| (w.start(), w.end())).unwrap_or((0, 0));
            let name = m[1].trim().to_lowercase();
            cur.push_str(&rest[..from]);
            rest = &rest[to..];
            if let Some(sound) = inline_sound(&name) {
                cur.push('<');
                cur.push_str(sound);
                cur.push('>');
            } else if has_words(&cur) {
                push(&mut out, &mut cur, &tag);
                tag = name;
            } else if tag.is_empty() {
                tag = name;
            } else {
                tag = format!("{tag}, {name}");
            }
        }
        cur.push_str(rest);
        if tag.is_empty() {
            cur.push('\n');
        } else if has_words(&cur) {
            push(&mut out, &mut cur, &tag);
            tag.clear();
        }
    }
    push(&mut out, &mut cur, &tag);
    out
}

/// The runs of one stretch of script in one voice, each with the whole style it is spoken in.
fn styled_runs(d: &TtsDirection, speaker: Option<&TtsSpeaker>, text: &str) -> Vec<(String, String)> {
    let own = speaker.and_then(|s| s.performance.as_deref());
    split_delivery(text)
        .into_iter()
        .map(|(run, tag)| {
            let style = style_text(d, own, &tag);
            (run, style)
        })
        .collect()
}

/// "Name: line" script → (index into `speakers`, what they say). A line nobody is named for goes to
/// the first speaker rather than being dropped.
fn script_turns(text: &str, speakers: &[TtsSpeaker]) -> Vec<(usize, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let named = l.split_once(':').and_then(|(name, said)| {
                speakers
                    .iter()
                    .position(|s| s.speaker.eq_ignore_ascii_case(name.trim()))
                    .map(|i| (i, said.trim().to_string()))
            });
            named.unwrap_or_else(|| (0, l.to_string()))
        })
        .filter(|(_, said)| !said.is_empty())
        .collect()
}

/// What one native call says, and in whose voice: (`contents` parts, `speechConfig`).
///
/// Two voices = one part per turn, each naming its speaker. The table must hold exactly two, so a
/// stretch only one of them speaks in (one half of a `[pause: N]` split) goes as that single voice.
fn gemini_request(req: &TtsRequest) -> (Vec<serde_json::Value>, serde_json::Value) {
    let one_voice = |sp: Option<&TtsSpeaker>, text: &str| {
        let voice = sp.map(|s| s.voice.clone()).filter(|v| !v.is_empty());
        let parts: Vec<serde_json::Value> = styled_runs(&req.direction, sp, text)
            .iter()
            .map(|(run, style)| speech_part(run, style, None))
            .collect();
        let voice = voice.unwrap_or_else(|| req.voice.clone());
        (parts, speech_config(&[(voice, None)]))
    };
    if req.speakers.is_empty() {
        return one_voice(None, &req.text);
    }
    let turns = script_turns(&req.text, &req.speakers);
    let first = turns.first().map(|t| t.0).unwrap_or(0);
    if turns.iter().all(|t| t.0 == first) {
        let said: Vec<&str> = turns.iter().map(|t| t.1.as_str()).collect();
        return one_voice(req.speakers.get(first), &said.join("\n"));
    }
    let parts = turns
        .iter()
        .flat_map(|(i, said)| {
            let sp = &req.speakers[*i];
            styled_runs(&req.direction, Some(sp), said)
                .into_iter()
                .map(|(run, style)| speech_part(&run, &style, Some(sp.speaker.as_str())))
                .collect::<Vec<_>>()
        })
        .collect();
    let voices: Vec<(String, Option<String>)> = req
        .speakers
        .iter()
        .map(|s| (s.voice.clone(), Some(s.speaker.clone())))
        .collect();
    (parts, speech_config(&voices))
}

/// `speechConfig` — one voice, or the table of two.
fn speech_config(voices: &[(String, Option<String>)]) -> serde_json::Value {
    if voices.len() <= 1 {
        let v = voices.first().map(|x| x.0.as_str()).unwrap_or("");
        return serde_json::json!({ "voiceConfig": { "voice": v } });
    }
    let configs: Vec<serde_json::Value> = voices
        .iter()
        .map(|(voice, speaker)| {
            serde_json::json!({
                "speaker": speaker.clone().unwrap_or_default(),
                "voiceConfig": { "voice": voice }
            })
        })
        .collect();
    serde_json::json!({ "multiSpeakerVoiceConfig": { "speakerVoiceConfigs": configs } })
}

/// One part: `text` is spoken word for word; how, and by whom, sits beside it.
fn speech_part(text: &str, style: &str, speaker: Option<&str>) -> serde_json::Value {
    let mut meta = serde_json::Map::new();
    if !style.is_empty() {
        meta.insert("style".to_string(), style.into());
    }
    if let Some(name) = speaker {
        meta.insert("speaker".to_string(), name.into());
    }
    let mut part = serde_json::json!({ "text": text });
    if !meta.is_empty() {
        part["speechMetadata"] = serde_json::Value::Object(meta);
    }
    part
}

/// The generateContent request: parts in `contents`, modality and voices in
/// `generationConfig`, model in the URL rather than the body.
fn tts_body(parts: Vec<serde_json::Value>, speech: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "contents": [{ "role": "user", "parts": parts }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": speech,
        },
    })
}

/// (base64, mime, sample rate, channels) for the audio in a response, wherever the
/// envelope puts it.
///
/// The guide names a convenience property and never prints the raw JSON, so this is
/// the one part of the move that could not be read off the page. Finding the block
/// beats hard-coding a path and then being wrong in a way that only shows up in
/// production: an audio block is a `data` string beside a mime type, and nothing else
/// in this response looks like that.
fn find_audio(v: &serde_json::Value) -> Option<(&str, &str, Option<u64>, Option<u64>)> {
    match v {
        serde_json::Value::Object(o) => {
            let mime = o
                .get("mime_type")
                .or_else(|| o.get("mimeType"))
                .and_then(serde_json::Value::as_str);
            let audio = o.get("type").and_then(serde_json::Value::as_str) == Some("audio")
                || mime.map_or(false, |m| m.starts_with("audio/"));
            if audio {
                if let Some(d) = o.get("data").and_then(serde_json::Value::as_str) {
                    return Some((
                        d,
                        mime.unwrap_or(""),
                        o.get("sample_rate")
                            .or_else(|| o.get("sampleRate"))
                            .and_then(serde_json::Value::as_u64),
                        o.get("channels").and_then(serde_json::Value::as_u64),
                    ));
                }
            }
            o.values().find_map(find_audio)
        }
        serde_json::Value::Array(a) => a.iter().find_map(find_audio),
        _ => None,
    }
}

/// Sample rate and channel count from the block, falling back to the mime's `rate=`
/// and then to the 24 kHz mono every Gemini TTS response has been.
fn audio_shape(mime: &str, srate: Option<u64>, chans: Option<u64>) -> (u32, u16) {
    let rate = srate
        .and_then(|r| u32::try_from(r).ok())
        .or_else(|| {
            mime.split(';')
                .find_map(|x| x.trim().strip_prefix("rate="))
                .and_then(|r| r.trim().parse::<u32>().ok())
        })
        .filter(|r| *r >= 8000 && *r <= 48000)
        .unwrap_or(24000);
    let ch = chans
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| *c == 1 || *c == 2)
        .unwrap_or(1);
    (rate, ch)
}

/// The provider's audio as the one WAV shape the rest of this file reads by offset: a 44-byte
/// header, 16-bit samples, nothing after them.
///
/// The bytes say whether this is already a container; the mime is only a label. A container is
/// opened rather than passed on, because more than samples can follow the header — 3.8 appends some
/// 8 KB of metadata after the sound, and read as sound it is a burst of noise at the end.
fn plain_wav(bytes: Vec<u8>, mime: &str, srate: Option<u64>, chans: Option<u64>) -> Vec<u8> {
    if !bytes.starts_with(b"RIFF") {
        let (rate, ch) = audio_shape(mime, srate, chans);
        return pcm_to_wav(&bytes, rate, ch, 16);
    }
    if let Some((pcm, rate, ch)) = wav_samples(&bytes) {
        return pcm_to_wav(pcm, rate, ch, 16);
    }
    bytes
}

/// (samples, rate, channels) of a 16-bit PCM WAV, found by walking its chunks.
fn wav_samples(b: &[u8]) -> Option<(&[u8], u32, u16)> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut fmt: Option<(u32, u16)> = None;
    let mut i = 12usize;
    while i + 8 <= b.len() {
        let len = u32_at(i + 4) as usize;
        let body = i + 8;
        if &b[i..i + 4] == b"fmt " && body + 16 <= b.len() {
            if u16_at(body) != 1 || u16_at(body + 14) != 16 {
                return None; // not 16-bit PCM
            }
            fmt = Some((u32_at(body + 4), u16_at(body + 2)));
        } else if &b[i..i + 4] == b"data" {
            let (rate, ch) = fmt?;
            // A writer that streamed leaves the length at its maximum; the file's end is the end.
            let end = body.saturating_add(len).min(b.len());
            return Some((&b[body..end], rate, ch));
        }
        i = body.saturating_add(len).saturating_add(len & 1);
    }
    None
}

/// PCM (16-bit LE) → WAV with a plain 44-byte header.
fn pcm_to_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let byte_rate = sample_rate * channels as u32 * (bits as u32 / 8);
    let block_align = channels * (bits / 8);
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Samples and rate of a WAV — for joining segments and turns with silence between them.
fn wav_pcm(audio: &[u8]) -> Option<(Vec<u8>, u32)> {
    let (pcm, rate, _) = wav_samples(audio)?;
    (8000..=48000).contains(&rate).then(|| (pcm.to_vec(), rate))
}

/// pause 마커 분할 — "[pause: 10]" / "{pause 10}" 류 **단독 줄**(대괄호/중괄호로 시작)을 만나면 거기서
/// 끊고 그 뒤에 N초 무음을 둔다. 각 세그먼트 = (스크립트 텍스트, 뒤따르는 무음 초). 마커는 화자 수·provider
/// 무관하게 무음을 끼우기 위함(시험 문항 사이 마킹 시간·받아쓰기 간격 등 범용 — 시험별 길이는 스킬이 지정).
fn split_pause_segments(text: &str) -> Vec<(String, f64)> {
    let parse_pause = |line: &str| -> Option<f64> {
        let t = line.trim();
        if !(t.starts_with('[') || t.starts_with('{')) {
            return None; // 산문 오탐 방지 — 대괄호/중괄호 시작만 마커로 인정.
        }
        let inner = t.trim_matches(|c| c == '[' || c == ']' || c == '{' || c == '}').trim();
        if !inner.to_lowercase().starts_with("pause") {
            return None;
        }
        let num: String = inner[4..].chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
        num.parse::<f64>().ok().filter(|n| *n > 0.0 && *n <= 60.0)
    };
    let mut segs: Vec<(String, f64)> = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        if let Some(secs) = parse_pause(line) {
            if !cur.trim().is_empty() {
                segs.push((cur.trim().to_string(), secs));
                cur.clear();
            } else if let Some(last) = segs.last_mut() {
                last.1 += secs; // 연속 pause / 빈 텍스트 → 직전 무음에 누적.
            }
            continue;
        }
        cur.push_str(line);
        cur.push('\n');
    }
    if !cur.trim().is_empty() {
        segs.push((cur.trim().to_string(), 0.0));
    }
    if segs.is_empty() {
        segs.push((text.trim().to_string(), 0.0));
    }
    segs
}


/// 멀티스피커 줄의 화자 접두 정규화 — native multispeaker 는 선언된 화자와 매칭 안 되는 "Name:" 줄을
/// 낭독에서 건너뛴다(per-turn 은 첫 화자로 폴백하나 native 는 안 함 = 비대칭). 안내멘트를 "Directions: ..."
/// 처럼 화자 없이 쓰면 native 가 통째로 빼먹음 → 선언 안 된(또는 접두 없는) 줄을 **첫 화자**로 재귀속.
/// speakers 비었으면(단일 음성) 그대로(전체 낭독). 이미 유효 화자 줄은 불변(idempotent).
/// 합성 입력 텍스트 준비 — 단일 화자(1명)면 그 이름 접두만 제거(단일 voice 라 안 떼면 이름까지 낭독됨;
/// 추측이 아니라 알려진 단일 이름의 결정적 정규화). 2명+/0명 = 그대로 통과. 무라벨 줄 강제 화자주입은
/// 제거함 — 잘못 만든 스크립트를 합성단에서 추측 보정하면 화자 오배정(2번째 턴 라벨 빼먹으면 1번째가 읽음)·
/// 정렬 밀림 같은 2차 문제를 만든다. 라벨 정확성은 프롬프트/스킬 책임(multiSpeaker 가 "Name: line" 직접 파싱).
fn prep_synth_text(text: &str, speakers: &[TtsSpeaker]) -> String {
    if speakers.len() == 1 {
        let pfx = format!("{}:", speakers[0].speaker);
        text.lines()
            .map(|l| {
                let t = l.trim_start();
                t.strip_prefix(&pfx).map(|r| r.trim_start().to_string()).unwrap_or_else(|| l.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod gemini_request_tests {
    use super::*;

    fn speaker(name: &str, voice: &str, performance: Option<&str>) -> TtsSpeaker {
        TtsSpeaker {
            speaker: name.to_string(),
            voice: voice.to_string(),
            performance: performance.map(str::to_string),
            gender: None,
        }
    }

    fn request(text: &str, speakers: Vec<TtsSpeaker>, performance: Option<&str>) -> TtsRequest {
        TtsRequest {
            provider: "gemini".to_string(),
            model: GEMINI_TTS_DEFAULT.to_string(),
            text: text.to_string(),
            voice: "Kore".to_string(),
            speakers,
            direction: TtsDirection {
                performance: performance.map(str::to_string),
                ..Default::default()
            },
            align: true,
            wav: false,
        }
    }

    /// The words are the script and nothing else; the direction rides beside them.
    #[test]
    fn direction_never_travels_in_the_words() {
        let script = "첫 줄입니다.\nThe second line.";
        let mut req = request(script, vec![], Some("brisk"));
        let (parts, speech) = gemini_request(&req);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], script);
        assert_eq!(parts[0]["speechMetadata"]["style"], "brisk");
        assert_eq!(speech["voiceConfig"]["voice"], "Kore");

        req.direction.profile = Some("a lecturer".to_string());
        let (parts, _) = gemini_request(&req);
        assert_eq!(parts[0]["text"], script);
        assert_eq!(
            parts[0]["speechMetadata"]["style"],
            "Audio profile: a lecturer\nPerformance: brisk"
        );

        req.direction = TtsDirection::default();
        let (parts, _) = gemini_request(&req);
        assert!(parts[0].get("speechMetadata").is_none());
    }

    /// Two voices: a part per turn, each with its speaker and that speaker's own delivery.
    #[test]
    fn a_dialogue_is_one_part_per_turn() {
        let cast = vec![
            speaker("Woman", "Aoede", Some("British accent")),
            speaker("Man", "Puck", None),
        ];
        let req = request("Woman: Is it late?\nman: By an hour.\nWoman: Oh no.", cast, None);
        let (parts, speech) = gemini_request(&req);
        let said: Vec<(&str, &str)> = parts
            .iter()
            .map(|p| {
                (p["speechMetadata"]["speaker"].as_str().unwrap(), p["text"].as_str().unwrap())
            })
            .collect();
        assert_eq!(said, [("Woman", "Is it late?"), ("Man", "By an hour."), ("Woman", "Oh no.")]);
        assert_eq!(parts[0]["speechMetadata"]["style"], "British accent");
        assert!(parts[1]["speechMetadata"].get("style").is_none());
        let table = &speech["multiSpeakerVoiceConfig"]["speakerVoiceConfigs"];
        assert_eq!(table.as_array().map(Vec::len), Some(2));
        assert_eq!(table[1]["voiceConfig"]["voice"], "Puck");
    }

    /// The two-voice table is refused unless both speak, so a stretch with one speaker is plain.
    #[test]
    fn a_stretch_only_one_of_them_speaks_in_is_a_single_voice() {
        let cast = vec![speaker("Woman", "Aoede", None), speaker("Man", "Puck", Some("slow"))];
        let req = request("Man: Number one.\nMan: A. At noon.", cast, None);
        let (parts, speech) = gemini_request(&req);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "Number one.\nA. At noon.");
        assert_eq!(parts[0]["speechMetadata"]["style"], "slow");
        assert_eq!(speech["voiceConfig"]["voice"], "Puck");
    }

    /// A sound stays in the text in the form the model performs; a way of speaking leaves it.
    #[test]
    fn a_delivery_tag_is_never_left_to_be_read_aloud() {
        let runs = |t: &str| split_delivery(t);
        let own = |t: &str, d: &str| (t.to_string(), d.to_string());
        assert_eq!(
            runs("Ready. [very fast] Grab your coat.\nThank you. [sighs]"),
            [own("Ready.", ""), own("Grab your coat.", "very fast"), own("Thank you. <sigh>", "")]
        );
        assert_eq!(
            runs("<whispers> Quiet now.\n[laughs] Sorry. [long pause] Go on."),
            [own("<whispers> Quiet now.\n<laugh> Sorry. <long pause> Go on.", "")]
        );
        assert_eq!(
            runs("[tired][very slow] Good night.\n[excited]\nGood morning!\nHello."),
            [own("Good night.", "tired, very slow"), own("Good morning!", "excited"), own("Hello.", "")]
        );
        // An answer label is not a tag, and neither is a Korean bracket.
        assert_eq!(runs("[A] At noon. [정답] 4번"), [own("[A] At noon. [정답] 4번", "")]);
    }

    /// 3.8 answers with a whole WAV and metadata after the samples — neither is sound.
    #[test]
    fn what_follows_the_samples_is_not_sound() {
        let pcm: Vec<u8> = (0..400u16).flat_map(|n| n.to_le_bytes()).collect();
        let clean = pcm_to_wav(&pcm, 24000, 1, 16);
        let mut sent = clean.clone();
        sent.extend_from_slice(b"C2PA");
        sent.extend_from_slice(&6u32.to_le_bytes());
        sent.extend_from_slice(&[7u8; 6]);
        assert_eq!(plain_wav(sent.clone(), "audio/wav", None, None), clean);
        assert_eq!(wav_pcm(&sent), Some((pcm.clone(), 24000)));
        // Raw samples still get their header.
        assert_eq!(plain_wav(pcm, "audio/L16;codec=pcm;rate=24000", None, None), clean);
    }
}

#[cfg(test)]
mod align_tests {
    use super::coarse_to_fine_lines;

    /// 실측 회귀 — 라벨 낭독형 시험지 오디오(TOEIC Part 1). 아래 gap 13개는 서버 wav
    /// (33.80s, 24kHz)를 `signal_align` 과 **같은 방식**으로 잰 값이다: 5ms 프레임 mean-abs
    /// 엔벨로프, 임계 = 최대치의 6%, 양 끝 제외한 interior 무음, 후보는 ≥0.25s.
    ///
    /// 이 오디오가 어려운 이유 두 가지가 실제로 다 들어있다:
    ///   1. 각 보기가 "A." + 쉼 + 문장 구조라 **줄마다 쉼이 2개**(라벨 뒤 0.70~0.78)
    ///   2. 앞의 긴 안내문 안에도 **문장 쉼 5개**(0.39~0.80) — 라벨 쉼보다 긴 것도 있다
    /// 그래서 경계 4개를 뽑는데 후보가 13개다.
    ///
    /// 옛 점수 `-|t-exp| + 2.0·dur` 는 안내문(16초)이 음절가중 기대시각을 뒤로 밀어 진짜
    /// 문장 경계(25.12, 0.95s) 대신 다음 줄 라벨 뒤 쉼(26.38, 0.71s)을 골랐다 — 운영 산출물
    /// (tts-152afa11….wav.lrc.json)에 B 줄이 [22.02→26.38] 로 남아 있었고, 실제 발화는
    /// 25.1 에 끝나 노래방 fill 이 발화보다 늦고 다음 줄 라벨 "C."(26.10)까지 삼켰다.
    #[test]
    fn label_and_intra_paragraph_pauses_are_not_line_boundaries() {
        let parsed: Vec<(Option<String>, String)> = [
            "Directions: For each question in this part, you will hear four statements about a picture in your test book. These statements will be spoken only one time, and will not be printed in your test book. Select the statement that best describes what you see in the picture.",
            "A. The woman is putting a binder on a shelf.",
            "B. The woman is opening a laptop computer.",
            "C. Some chairs are being arranged around a table.",
            "D. Some documents are scattered across the floor.",
        ]
        .iter()
        .map(|t| (None, t.to_string()))
        .collect();

        // (start, end, dur, minenv) — 전부 실측.
        let gaps: Vec<(f64, f64, f64, f64)> = vec![
            (1.04, 1.80, 0.76, 1.6),  //   안내문 내부 문장 쉼
            (3.50, 3.90, 0.40, 3.7),  //   안내문 내부
            (6.98, 7.77, 0.80, 1.6),  //   안내문 내부 — 라벨 쉼보다 길다
            (10.29, 10.68, 0.39, 3.7), //  안내문 내부
            (12.51, 13.28, 0.77, 1.6), //  안내문 내부
            (16.62, 17.89, 1.27, 0.7), // ← Directions | A  (진짜)
            (18.15, 18.93, 0.78, 1.0), //   A 라벨 뒤
            (21.07, 22.02, 0.95, 0.0), // ← A | B            (진짜)
            (22.27, 23.00, 0.74, 0.4), //   B 라벨 뒤
            (25.12, 26.07, 0.95, 0.7), // ← B | C            (진짜)
            (26.38, 27.09, 0.71, 0.9), //   C 라벨 뒤 — 옛 로직이 B|C 로 오인한 그 쉼
            (29.23, 30.21, 0.97, 0.2), // ← C | D            (진짜)
            (30.45, 31.14, 0.70, 0.0), //   D 라벨 뒤
        ];
        let (starts, ends) = coarse_to_fine_lines(&parsed, &gaps, &gaps, 0.30, 33.20);

        assert_eq!(starts.len(), 5);
        assert_eq!(ends.len(), 5);
        // 진짜 경계 4개만 골라야 한다(라벨 쉼·안내문 내부 쉼 9개는 전부 탈락).
        for (i, want) in [16.62, 21.07, 25.12, 29.23].iter().enumerate() {
            assert!(
                (ends[i] - want).abs() < 0.05,
                "줄 {i} 끝 = {} (기대 {want})",
                ends[i]
            );
        }
        for (i, want) in [17.89, 22.02, 26.07, 30.21].iter().enumerate() {
            assert!(
                (starts[i + 1] - want).abs() < 0.05,
                "줄 {} 시작 = {} (기대 {want})",
                i + 1,
                starts[i + 1]
            );
        }
        // 옛 버그값이 다시 나오지 않는지 못 박기 — B 줄이 라벨 쉼까지 삼키면 26.38.
        assert!((ends[2] - 26.38).abs() > 0.5, "B 줄이 다음 라벨 쉼을 삼켰다");
        // C 줄은 26.07 에 시작해 26.10 의 "C." 낭독을 품어야 한다.
        assert!(starts[3] < 26.10, "C 줄이 자기 라벨 낭독을 놓쳤다 ({})", starts[3]);
    }
}

#[cfg(test)]
mod heard_tests {
    use super::*;

    fn lines(texts: &[&str]) -> Vec<(Option<String>, String)> {
        texts.iter().map(|t| (None, t.to_string())).collect()
    }

    fn heard(words: &[(&str, f64, f64)]) -> Vec<TtsWord> {
        words.iter().map(|&(w, start, end)| TtsWord { word: w.to_string(), start, end }).collect()
    }

    /// (word, start, end) of everything that came out, times in hundredths.
    fn placed(out: &[TtsLine]) -> Vec<(String, i64, i64)> {
        let t = |x: f64| (x * 100.0).round() as i64;
        out.iter().flat_map(|l| &l.words).map(|w| (w.word.clone(), t(w.start), t(w.end))).collect()
    }

    fn row(w: &str, a: i64, b: i64) -> (String, i64, i64) {
        (w.to_string(), a, b)
    }

    #[test]
    fn the_page_keeps_the_script_and_takes_only_the_times() {
        // "affect" was heard as "effect", and the marks are the script's own.
        let out = words_onto_script(
            &lines(&["Does it affect us?", "네, 그렇습니다."]),
            &heard(&[
                ("Does", 0.1, 0.3), ("it", 0.3, 0.4), ("effect", 0.4, 0.8), ("us", 0.8, 1.0),
                ("네", 1.5, 1.7), ("그렇습니다", 1.8, 2.4),
            ]),
            Some(2.5),
        )
        .unwrap();
        assert_eq!(placed(&out), [
            row("Does", 10, 30), row("it", 30, 40), row("affect", 40, 80), row("us?", 80, 100),
            row("네,", 150, 170), row("그렇습니다.", 180, 240),
        ]);
        assert_eq!((out[1].start, out[1].end), (1.5, 2.4));
        assert_eq!(out[1].text, "네, 그렇습니다.");
    }

    #[test]
    fn another_spacing_is_the_same_text() {
        // Heard as one word, written as three — and the other way round.
        let out = words_onto_script(
            &lines(&["할 수 있다 시작합니다"]),
            &heard(&[("할수있다", 1.0, 2.0), ("시작", 2.2, 2.6), ("합니다", 2.6, 3.2)]),
            None,
        )
        .unwrap();
        assert_eq!(placed(&out), [
            row("할", 100, 125), row("수", 125, 150), row("있다", 150, 200), row("시작합니다", 220, 320),
        ]);
    }

    #[test]
    fn a_word_written_another_way_fits_between_its_neighbours() {
        let out = words_onto_script(
            &lines(&["The train leaves at 9:30 tomorrow morning"]),
            &heard(&[
                ("The", 0.0, 0.1), ("train", 0.1, 0.5), ("leaves", 0.5, 0.9), ("at", 0.9, 1.0),
                ("nine", 1.1, 1.4), ("thirty", 1.4, 1.8), ("tomorrow", 1.9, 2.4), ("morning", 2.4, 2.9),
            ]),
            None,
        )
        .unwrap();
        let got = placed(&out);
        assert_eq!(got[3], row("at", 90, 100));
        assert_eq!(got[4], row("9:30", 100, 190));
        assert_eq!(got[5], row("tomorrow", 190, 240));
    }

    #[test]
    fn a_line_the_listener_missed_does_not_move_the_rest() {
        let out = words_onto_script(
            &lines(&["one two three four five six", "seven eight", "nine ten eleven twelve"]),
            &heard(&[
                ("one", 0.0, 0.2), ("two", 0.2, 0.4), ("three", 0.4, 0.6), ("four", 0.6, 0.8),
                ("five", 0.8, 1.0), ("six", 1.0, 1.2), ("nine", 2.0, 2.2), ("ten", 2.2, 2.4),
                ("eleven", 2.4, 2.7), ("twelve", 2.7, 3.0),
            ]),
            Some(3.1),
        )
        .unwrap();
        assert_eq!((out[1].start, out[1].end), (1.2, 2.0));
        assert_eq!(out[2].start, 2.0);
    }

    #[test]
    fn a_word_dropped_whole_is_found_inside_the_one_before() {
        // The listener gave "정리하겠습니다" the time of the two words it skipped.
        let out = words_onto_script(
            &lines(&["정리하겠습니다. 끊어 읽으면, 일이 점점 더 모듈화"]),
            &heard(&[
                ("정리하겠습니다.", 0.3, 2.7), ("일이", 2.7, 3.4), ("점점", 3.4, 4.0), ("더", 4.0, 4.3),
                ("모듈화", 4.3, 5.1),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(placed(&out)[..4], [
            row("정리하겠습니다.", 30, 170), row("끊어", 170, 210), row("읽으면,", 210, 270), row("일이", 270, 340),
        ]);
    }

    #[test]
    fn a_word_after_a_silence_starts_when_the_sound_does() {
        let mut out = words_onto_script(
            &lines(&["A. The woman sits", "B. The man"]),
            &heard(&[
                ("A", 0.2, 0.9), ("The", 0.9, 1.3), ("woman", 1.3, 1.7), ("sits", 1.7, 3.2),
                ("B", 3.2, 3.6), ("The", 4.1, 4.3), ("man", 4.3, 4.8),
            ]),
            None,
        )
        .unwrap();
        let gap = |a: f64, b: f64| (a, b, b - a, 0.0);
        settle_on_pauses(&mut out, &Sound {
            // The last is the closure of a consonant inside a word, not a pause.
            gaps: vec![gap(0.5, 1.0), gap(2.1, 3.3), gap(3.6, 4.0), gap(4.40, 4.45)],
            onset: 0.3,
            offset: 4.8,
            thr: 1.0,
        });
        assert_eq!(placed(&out), [
            row("A.", 30, 50), row("The", 100, 130), row("woman", 130, 170), row("sits", 170, 210),
            row("B.", 330, 360), row("The", 400, 430), row("man", 430, 480),
        ]);
        assert_eq!((out[0].start, out[0].end, out[1].start), (0.3, 2.1, 3.3));
    }

    #[test]
    fn a_consonant_closing_is_not_a_pause() {
        let gap = |a: f64, b: f64| (a, b, b - a, 0.0);
        let mut out = words_onto_script(
            &lines(&["test book now"]),
            &heard(&[("test", 2.5, 2.88), ("book", 2.88, 3.2), ("now", 3.2, 3.6)]),
            None,
        )
        .unwrap();
        settle_on_pauses(&mut out, &Sound { gaps: vec![gap(2.96, 3.09)], onset: 2.5, offset: 3.6, thr: 1.0 });
        assert_eq!(placed(&out), [row("test", 250, 288), row("book", 288, 320), row("now", 320, 360)]);
    }

    #[test]
    fn another_text_is_refused() {
        let words = heard(&[("completely", 0.0, 0.5), ("different", 0.5, 1.0), ("subject", 1.0, 1.5)]);
        assert!(words_onto_script(&lines(&["오늘 날씨가 참 좋습니다"]), &words, None).is_none());
        assert!(words_onto_script(&lines(&["hi"]), &words, None).is_none());
        assert!(words_onto_script(&lines(&["hi"]), &[], None).is_none());
        // Right words, but times past the end of the sound.
        assert!(words_onto_script(&lines(&["completely different subject"]), &words, Some(0.5)).is_none());
    }

    #[test]
    fn ten_minutes_of_speech_stays_in_step() {
        // Every ninth word is misheard and one in fifty is lost.
        let script: Vec<String> = (0..1500).map(|i| format!("word{}x", i * 7919 % 4999)).collect();
        let words: Vec<TtsWord> = script
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 50 != 7)
            .map(|(i, w)| TtsWord {
                word: if i % 9 == 4 { "mumble".to_string() } else { w.clone() },
                start: i as f64 * 0.4,
                end: i as f64 * 0.4 + 0.3,
            })
            .collect();
        let out = words_onto_script(&lines(&[&script.join(" ")]), &words, Some(600.0)).unwrap();
        for (i, w) in out[0].words.iter().enumerate() {
            assert!((w.start - i as f64 * 0.4).abs() < 0.45, "{i} {w:?}");
        }
    }

    #[test]
    fn the_transcript_is_read_across_its_parts() {
        let json = serde_json::json!({ "candidates": [{ "content": { "parts": [
            { "audioTranscription": { "words": [{ "word": "안녕", "endOffset": "0.480s" }] } },
            { "text": "no words here" },
            { "audioTranscription": { "words": [{ "word": " hello ", "startOffset": "1.040s", "endOffset": "1.5s" }] } },
        ] } }] });
        let got: Vec<_> = transcribed_words(&json).into_iter().map(|w| (w.word, w.start, w.end)).collect();
        assert_eq!(got, [("안녕".to_string(), 0.0, 0.48), ("hello".to_string(), 1.04, 1.5)]);
        assert!(transcribed_words(&serde_json::json!({ "promptFeedback": {} })).is_empty());
    }
}

#[cfg(test)]
mod weight_tests {
    use super::{is_function_word, syllables, word_weight};

    #[test]
    fn numbers_speak_as_digits() {
        // Old code collapsed these to 1 (alphabetic filter) — fills rushed past times/prices.
        assert_eq!(syllables("9:45"), 3); // "nine forty-five" ≈ 4 — 3 is the digit first-order
        assert_eq!(syllables("2024"), 4);
        assert_eq!(syllables("$4.50"), 3);
        assert_eq!(syllables("7"), 1);
    }

    #[test]
    fn acronyms_spell_letter_by_letter() {
        assert_eq!(syllables("CEO"), 3); // see-ee-oh
        assert_eq!(syllables("HR"), 2);
        assert_eq!(syllables("VIP"), 3);
        assert_eq!(syllables("HTML"), 4); // 4 letters, no vowels → spelled
        assert_eq!(syllables("NASA"), 2); // 4 letters WITH vowels → spoken as a word
        assert_eq!(syllables("B2B"), 3); // bee-to-bee: 2 letters + 1 digit
    }

    #[test]
    fn hangul_speaks_letter_by_letter() {
        assert_eq!(syllables("네,"), 1);
        assert_eq!(syllables("그렇습니다."), 5);
        assert_eq!(syllables("CEO가"), 4);
    }

    #[test]
    fn normal_words_unchanged() {
        assert_eq!(syllables("meeting"), 2);
        assert_eq!(syllables("available"), 3); // silent trailing-e rule (spoken 4 — known approximation)
        assert_eq!(syllables("Tom"), 1); // capitalized ≠ all-caps acronym
        assert_eq!(syllables("I"), 1);
    }

    #[test]
    fn function_words_discounted() {
        assert!(is_function_word("the"));
        assert!(is_function_word("with"));
        assert!(!is_function_word("meeting"));
        // "the" (1 syl + 2 cons = 2.0 base) discounted below a content monosyllable.
        assert!(word_weight("the") < word_weight("desk"));
        // Trailing punctuation doesn't break the closed-set match.
        assert!(word_weight("to,") < 2.0);
    }
}
