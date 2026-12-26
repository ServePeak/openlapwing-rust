//! Model modality detection ported from
//! `internal/config/model_modality.go` (`DetectModelModality` and helpers).
//! Precedence and token lists mirror Go exactly (TTS before STT, embedding
//! before video/image, video before image so "image-to-video" is video).

/// True when `tok` occurs in `nl` not immediately preceded by an ASCII
/// letter (Go `containsBoundaryToken`).
fn contains_boundary_token(nl: &str, tok: &str) -> bool {
    let mut start = 0usize;
    while start < nl.len() {
        let Some(rel) = nl[start..].find(tok) else { break };
        let pos = start + rel;
        if pos == 0 {
            return true;
        }
        let prev = nl.as_bytes()[pos - 1];
        if !(prev.is_ascii_alphabetic()) {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn any_contains(nl: &str, toks: &[&str]) -> bool {
    toks.iter().any(|t| nl.contains(t))
}

fn any_boundary(nl: &str, toks: &[&str]) -> bool {
    toks.iter().any(|t| contains_boundary_token(nl, t))
}

/// Go `DetectModelModality`: returns the modality string
/// ("chat", "image", "audio_tts", "audio_stt", "music", "video",
/// "embedding", "rerank", "robotics", "computer_use", "other").
pub fn detect_model_modality(name: &str) -> &'static str {
    let nl = name.trim().to_lowercase();
    if nl.is_empty() {
        return "chat";
    }
    // Text-to-speech (before STT).
    if any_contains(
        &nl,
        &["-tts", "tts-preview", "tts-1", "text-to-speech", "kokoro", "chatterbox", "f5-tts", "dia-tts", "playai-tts"],
    ) {
        return "audio_tts";
    }
    if nl.starts_with("tts/") || nl.starts_with("tts-") || nl.ends_with("/tts") || nl == "tts" {
        return "audio_tts";
    }
    // Audio transcription.
    if any_contains(&nl, &["transcribe", "whisper", "voxtral", "speech-to-text", "parakeet-", "-asr-", "/asr"])
        || nl.ends_with("-asr")
    {
        return "audio_stt";
    }
    // Music generation.
    if any_contains(&nl, &["diffrhythm", "stable-audio", "yue-", "/music", "-music", "music-"]) {
        return "music";
    }
    if any_boundary(&nl, &["lyria", "suno", "udio", "musicgen"]) {
        return "music";
    }
    // Robotics / computer-use.
    if nl.contains("robotics") {
        return "robotics";
    }
    if nl.contains("computer-use") {
        return "computer_use";
    }
    // Non-chat utility models (before video/image).
    if any_contains(&nl, &["embedding", "nv-embed", "nvclip", "-embed", "embed-", "/embed"]) {
        return "embedding";
    }
    if nl.contains("rerank") {
        return "rerank";
    }
    if any_contains(
        &nl,
        &[
            "moderation", "-ocr", "ocr-", "/ocr", "detector", "classifier",
            "prompt-guard", "llama-guard", "nemoguard", "safety-guard", "content-safety", "shieldgemma",
            "-guard-", "/guard-",
            "gliner2-pii", "pplx-decider", "-decider", "-decision", "decision-",
        ],
    ) || nl.ends_with("-guard") || nl.ends_with("/guard") {
        return "other";
    }
    if nl.ends_with("-live")
        || nl.contains("-live-")
        || nl.starts_with("gemini-live")
        || contains_boundary_token(&nl, "genie-")
        || nl == "genie-4"
    {
        return "other";
    }
    // Video generation (before image).
    if any_contains(&nl, &["-video", "video-", "/video", "/veo", "/sora", "ltx-video", "hunyuan-video", "gemini-omni"]) {
        return "video";
    }
    if any_boundary(
        &nl,
        &["veo-", "veo3", "veo2", "sora-", "kling", "hailuo", "seedance", "cogvideo", "runway", "vidu", "wan2", "wan-", "wan/", "happywan", "mochi-", "pika-"],
    ) {
        return "video";
    }
    if nl == "sora" || nl == "veo" || nl == "veo-2" || nl == "veo-3" {
        return "video";
    }
    // Image generation.
    if any_contains(&nl, &["image", "banana", "imagen", "dall-e", "stable-diffusion", "gpt-image", "aura-flow", "z-image"]) {
        return "image";
    }
    if any_boundary(&nl, &["dalle", "flux", "sdxl", "sd3", "ideogram", "recraft", "hidream", "seedream", "midjourney", "kontext"]) {
        return "image";
    }
    "chat"
}

/// Go `IsSupportedMultimodalModelName`.
pub fn is_supported_multimodal_model_name(name: &str) -> bool {
    matches!(detect_model_modality(name), "image" | "audio_tts" | "audio_stt" | "music" | "video")
}

/// Go `IsChatCapableModelName`.
pub fn is_chat_capable_model_name(name: &str) -> bool {
    detect_model_modality(name) == "chat"
}

/// Go `NormalizeModelID`: trim, strip "google/" then "models/" prefixes
/// (case-insensitive).
pub fn normalize_model_id(m: &str) -> String {
    let mut res = m.trim().to_string();
    if res.len() >= "google/".len() && res[.."google/".len()].eq_ignore_ascii_case("google/") {
        res = res["google/".len()..].to_string();
    }
    if res.len() >= "models/".len() && res[.."models/".len()].eq_ignore_ascii_case("models/") {
        res = res["models/".len()..].to_string();
    }
    res
}

/// Go `adapter.IsMediaOnlyProviderType` (internal/adapter/media.go:93).
pub fn is_media_only_provider_type(prov_type: &str) -> bool {
    matches!(
        prov_type.trim().to_lowercase().as_str(),
        "fal" | "fal_ai" | "kie" | "kie_ai" | "replicate"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modality_classification_mirrors_go() {
        assert_eq!(detect_model_modality("oracle-chat-model"), "chat");
        assert_eq!(detect_model_modality("gemini-oracle-flash"), "chat");
        assert_eq!(detect_model_modality("gpt-image-1"), "image");
        assert_eq!(detect_model_modality("image-to-video"), "video");
        assert_eq!(detect_model_modality("dall-e-3"), "image");
        assert_eq!(detect_model_modality("whisper-large-v3"), "audio_stt");
        assert_eq!(detect_model_modality("voxtral-mini-tts-24"), "audio_tts");
        assert_eq!(detect_model_modality("tts-1"), "audio_tts");
        assert_eq!(detect_model_modality("text-embedding-3-small"), "embedding");
        // v0.1.19 c056000 guard/safety classifications
        assert_eq!(detect_model_modality("meta-llama/llama-guard-3-8b"), "other");
        assert_eq!(detect_model_modality("nvidia/nemoguard-content-safety"), "other");
        assert_eq!(detect_model_modality("google/shieldgemma-2b"), "other");
        assert_eq!(detect_model_modality("my-custom-guard"), "other");
        assert_eq!(detect_model_modality("vendor/guard"), "other");
        assert_eq!(detect_model_modality("bge-reranker-v2"), "rerank");
        assert_eq!(detect_model_modality("suno-v4"), "music");
        assert_eq!(detect_model_modality("kling-v2"), "video");
        assert_eq!(detect_model_modality("inkling-video-1"), "video"); // "kling" inside "inkling" preceded by letter, but "-video" matches first
        assert_eq!(detect_model_modality(""), "chat");
        assert!(is_supported_multimodal_model_name("imagen-4"));
        assert!(!is_supported_multimodal_model_name("oracle-chat-model"));
        assert!(is_chat_capable_model_name("claude-sonnet-4-5"));
        assert!(!is_chat_capable_model_name("flux-1-pro"));
    }

    #[test]
    fn normalize_strips_prefixes() {
        assert_eq!(normalize_model_id("google/gemini-2.5-pro"), "gemini-2.5-pro");
        assert_eq!(normalize_model_id("Google/Gemini"), "Gemini");
        assert_eq!(normalize_model_id("models/gemini-2.5-pro"), "gemini-2.5-pro");
        assert_eq!(normalize_model_id(" google/models/x "), "x");
        assert_eq!(normalize_model_id("oracle-chat-model"), "oracle-chat-model");
    }
}
