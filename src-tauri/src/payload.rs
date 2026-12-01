use std::{collections::HashMap, sync::Arc};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::models::{DisplaySettings, MediaKind};

mod generated {
    include!(concat!(env!("OUT_DIR"), "/payload_assets.rs"));
}

const REVIEW_SHADOW_STYLE_ID: &str = "antigravity-background-review-shadow-style";
const MAX_INLINE_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EARLY_INLINE_MEDIA_BYTES: usize = 192 * 1024;
const MAX_EARLY_SCRIPT_BYTES: usize = 400 * 1024;
const MEDIA_URL_SENTINEL: &str = "background-studio-media://pending";
pub const PENDING_MEDIA_URL_KEY: &str = "__BACKGROUND_STUDIO_PENDING_MEDIA_URL__";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionInput<'a> {
    sha256: &'a str,
    display: &'a DisplaySettings,
    kind: &'a MediaKind,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PayloadConfig<'a> {
    media_url: &'a str,
    media_kind: &'a MediaKind,
    display: &'a DisplaySettings,
    revision: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginIframePayloadConfig<'a> {
    display: &'a DisplaySettings,
    revision: &'a str,
}

#[derive(Clone)]
pub struct ActivePayload {
    pub script: String,
    pub revision: String,
    pub media_bytes: Arc<[u8]>,
    pub media_mime_type: String,
    pub early_script: Option<String>,
    pub plugin_iframe_script: String,
    pub plugin_iframe_revision: String,
}

#[derive(Clone)]
pub struct PayloadBundle {
    pub default: ActivePayload,
    pub independent_windows: bool,
    pub windows: HashMap<String, ActivePayload>,
}

impl PayloadBundle {
    pub fn payload_for(&self, target_id: &str) -> Option<&ActivePayload> {
        if self.independent_windows {
            self.windows.get(target_id)
        } else {
            Some(&self.default)
        }
    }
}

fn digest(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    format!("{:x}", hasher.finalize())
}

fn render_script(
    media_url: &str,
    media_kind: &MediaKind,
    display: &DisplaySettings,
    payload_revision: &str,
) -> Result<String, String> {
    let serialized = serde_json::to_string(&PayloadConfig {
        media_url,
        media_kind,
        display,
        revision: payload_revision,
    })
    .map_err(|error| error.to_string())?
    .replace('<', "\\u003c");
    let css =
        serde_json::to_string(generated::BACKGROUND_CSS).map_err(|error| error.to_string())?;
    let review_css =
        serde_json::to_string(generated::REVIEW_SHADOW_CSS).map_err(|error| error.to_string())?;
    let review_style_id =
        serde_json::to_string(REVIEW_SHADOW_STYLE_ID).map_err(|error| error.to_string())?;
    Ok(generated::PAYLOAD_TEMPLATE
        .replace("${serialized}", &serialized)
        .replace("${css}", &css)
        .replace("${reviewShadowCss}", &review_css)
        .replace("${reviewShadowStyleId}", &review_style_id))
}

fn render_plugin_iframe_script(
    display: &DisplaySettings,
    plugin_revision: &str,
) -> Result<String, String> {
    let serialized = serde_json::to_string(&PluginIframePayloadConfig {
        display,
        revision: plugin_revision,
    })
    .map_err(|error| error.to_string())?
    .replace('<', "\\u003c");
    let css =
        serde_json::to_string(generated::PLUGIN_IFRAME_CSS).map_err(|error| error.to_string())?;
    Ok(generated::PLUGIN_IFRAME_PAYLOAD_TEMPLATE
        .replace("${serialized}", &serialized)
        .replace("${css}", &css))
}

pub fn build_active_payload_from_bytes(
    bytes: Vec<u8>,
    kind: &MediaKind,
    mime_type: &str,
    display: &DisplaySettings,
) -> Result<ActivePayload, String> {
    if bytes.len() as u64 > MAX_INLINE_MEDIA_BYTES {
        return Err("背景媒体超过 64 MB 内嵌上限，请选择更小的文件。".to_string());
    }
    let file_digest = {
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        format!("{:x}", hasher.finalize())
    };
    let revision_input = serde_json::to_vec(&RevisionInput {
        sha256: &file_digest,
        display,
        kind,
    })
    .map_err(|error| error.to_string())?;
    let revision = digest(&[&revision_input]);
    let payload_revision = digest(&[
        revision.as_bytes(),
        generated::BACKGROUND_CSS.as_bytes(),
        generated::REVIEW_SHADOW_CSS.as_bytes(),
    ]);
    let sentinel_literal =
        serde_json::to_string(MEDIA_URL_SENTINEL).map_err(|error| error.to_string())?;
    let pending_expression = format!(
        "window[{}]",
        serde_json::to_string(PENDING_MEDIA_URL_KEY).map_err(|error| error.to_string())?
    );
    let inline_script = render_script(MEDIA_URL_SENTINEL, kind, display, &payload_revision)?;
    if !inline_script.contains(&sentinel_literal) {
        return Err("背景媒体占位符生成失败。".to_string());
    }
    let script = inline_script.replacen(&sentinel_literal, &pending_expression, 1);
    let early_script = if bytes.len() <= MAX_EARLY_INLINE_MEDIA_BYTES {
        let media_url = format!("data:{mime_type};base64,{}", STANDARD.encode(&bytes));
        let candidate = render_script(&media_url, kind, display, &payload_revision)?;
        (candidate.len() <= MAX_EARLY_SCRIPT_BYTES).then_some(candidate)
    } else {
        None
    };
    let display_bytes = serde_json::to_vec(display).map_err(|error| error.to_string())?;
    let plugin_iframe_revision = digest(&[
        &display_bytes,
        generated::PLUGIN_IFRAME_CSS.as_bytes(),
        generated::PLUGIN_IFRAME_PAYLOAD_TEMPLATE.as_bytes(),
    ]);
    let plugin_iframe_script = render_plugin_iframe_script(display, &plugin_iframe_revision)?;
    Ok(ActivePayload {
        script,
        revision: payload_revision,
        media_bytes: Arc::from(bytes),
        media_mime_type: mime_type.to_string(),
        early_script,
        plugin_iframe_script,
        plugin_iframe_revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MediaKind;

    #[test]
    fn builds_payload_from_canonical_typescript_resource() {
        let payload = build_active_payload_from_bytes(
            b"payload bytes".to_vec(),
            &MediaKind::Image,
            "image/png",
            &DisplaySettings::default(),
        )
        .unwrap();
        assert!(payload.script.contains("antigravity-background-layer"));
        assert!(payload.script.contains("__ANTIGRAVITY_BACKGROUND_STUDIO__"));
        assert!(payload
            .script
            .contains(".text-background {\\n  color: var(--agbg-solid-background) !important;"));
        assert!(payload
            .script
            .contains("--background: transparent !important;"));
        assert!(payload.script.contains("[data-main-content-body"));
        assert!(payload.script.contains("[data-browser-hole]"));
        assert!(payload.script.contains(".absolute.pointer-events-none"));
        assert!(payload.script.contains("pre:has(.code-block)"));
        assert!(payload.script.contains("div:has(.code-block)"));
        assert!(payload.script.contains("data-has-browser-hole"));
        assert!(payload.script.contains(PENDING_MEDIA_URL_KEY));
        assert!(!payload.script.contains("data:image/png;base64,"));
        assert!(payload
            .early_script
            .as_deref()
            .is_some_and(|script| script.contains("data:image/png;base64,")));
        assert_eq!(payload.revision.len(), 64);
        assert!(payload
            .plugin_iframe_script
            .contains("__ANTIGRAVITY_BACKGROUND_STUDIO_PLUGIN__"));
        assert!(payload
            .plugin_iframe_script
            .contains("antigravity-background-plugin-style"));
        assert!(payload
            .plugin_iframe_script
            .contains("--sw-bg: transparent !important;"));
        assert!(payload.plugin_iframe_script.contains("--o2-card"));
        assert!(payload.plugin_iframe_script.contains(".toolbar.stuck"));
        assert!(!payload
            .plugin_iframe_script
            .contains("data:image/png;base64,"));
        assert_eq!(payload.plugin_iframe_revision.len(), 64);
    }

    #[test]
    fn keeps_large_media_out_of_cdp_script() {
        let bytes = vec![0x5a; 1024 * 1024];
        let payload = build_active_payload_from_bytes(
            bytes.clone(),
            &MediaKind::Image,
            "image/png",
            &DisplaySettings::default(),
        )
        .unwrap();
        assert_eq!(payload.media_bytes.len(), bytes.len());
        assert!(payload.early_script.is_none());
        assert!(payload.script.len() < MAX_EARLY_SCRIPT_BYTES);
    }
}
