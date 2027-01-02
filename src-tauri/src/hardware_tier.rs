//! Read-only Mac RAM class detection and local clean-up model recommendation.

use crate::managers::model::{default_quant_file, ModelDescriptor};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::cmp::Reverse;
use std::collections::HashMap;

const BYTES_PER_MIB: u64 = 1024 * 1024;
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum MacRamClass {
    #[serde(rename = "8gb")]
    Ram8Gb,
    #[serde(rename = "16gb")]
    Ram16Gb,
    #[serde(rename = "24_36gb")]
    Ram24To36Gb,
    #[serde(rename = "64plus_gb")]
    Ram64PlusGb,
}

impl MacRamClass {
    pub const fn max_cleanup_model_mb(self) -> u64 {
        match self {
            Self::Ram8Gb => 2_000,
            Self::Ram16Gb => 4_000,
            Self::Ram24To36Gb => 12_000,
            Self::Ram64PlusGb => 28_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct HardwareModelRecommendation {
    pub ram_gb: Option<u64>,
    pub ram_class: MacRamClass,
    pub model_id: String,
    pub display_name: String,
    pub size_mb: u64,
    pub reason_key: String,
    pub reason_params: HashMap<String, String>,
    pub language_fallback: bool,
}

pub fn bytes_to_ram_gb(bytes: u64) -> u64 {
    bytes.saturating_add(BYTES_PER_GIB / 2) / BYTES_PER_GIB
}

pub fn classify_mac_ram_gb(ram_gb: u64) -> MacRamClass {
    match ram_gb {
        0..=12 => MacRamClass::Ram8Gb,
        13..=23 => MacRamClass::Ram16Gb,
        24..=48 => MacRamClass::Ram24To36Gb,
        _ => MacRamClass::Ram64PlusGb,
    }
}

#[cfg(target_os = "macos")]
pub fn detect_mac_ram_gb() -> Option<u64> {
    let mut memsize: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let name = b"hw.memsize\0";
    // SAFETY: `name` is NUL-terminated and `memsize`/`size` are valid writable buffers.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast::<libc::c_char>(),
            (&mut memsize as *mut u64).cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u64>() && memsize > 0).then(|| bytes_to_ram_gb(memsize))
}

#[cfg(not(target_os = "macos"))]
pub fn detect_mac_ram_gb() -> Option<u64> {
    None
}

fn descriptor_size_mb(d: &ModelDescriptor) -> u64 {
    default_quant_file(&d.files, d.default_quant.as_deref())
        .map(|f| f.size_bytes / BYTES_PER_MIB)
        .unwrap_or(0)
}

fn normalize_base_lang(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "auto" {
        return "auto".to_string();
    }
    trimmed
        .split(['-', '_'])
        .next()
        .unwrap_or("auto")
        .to_string()
}

fn is_en_or_zh(base_lang: &str) -> bool {
    matches!(base_lang, "en" | "zh")
}

fn model_languages(d: &ModelDescriptor) -> &[String] {
    d.caps.languages.as_deref().unwrap_or(&[])
}

fn is_en_zh_only(d: &ModelDescriptor) -> bool {
    let langs = model_languages(d);
    !langs.is_empty() && langs.iter().all(|l| is_en_or_zh(&normalize_base_lang(l)))
}

fn is_multilingual(d: &ModelDescriptor) -> bool {
    model_languages(d)
        .iter()
        .any(|l| !is_en_or_zh(&normalize_base_lang(l)))
}

fn supports_dictation_language(d: &ModelDescriptor, base_lang: &str) -> bool {
    if base_lang == "auto" {
        return is_multilingual(d);
    }
    model_languages(d)
        .iter()
        .any(|l| normalize_base_lang(l) == base_lang)
}

fn candidate_rank_key(d: &ModelDescriptor) -> (i32, bool, Reverse<u32>, i32) {
    (
        (d.accuracy_score * 1000.0).round() as i32,
        d.recommended,
        Reverse(d.recommended_rank.unwrap_or(u32::MAX)),
        (d.speed_score * 1000.0).round() as i32,
    )
}

#[cfg(target_os = "macos")]
pub fn recommend_cleanup_model_for_current_platform(
    dictation_language: &str,
    catalog: &[ModelDescriptor],
) -> Option<HardwareModelRecommendation> {
    recommend_cleanup_model(detect_mac_ram_gb(), dictation_language, catalog)
}

#[cfg(not(target_os = "macos"))]
pub fn recommend_cleanup_model_for_current_platform(
    _dictation_language: &str,
    _catalog: &[ModelDescriptor],
) -> Option<HardwareModelRecommendation> {
    None
}

pub fn recommend_cleanup_model(
    ram_gb: Option<u64>,
    dictation_language: &str,
    catalog: &[ModelDescriptor],
) -> Option<HardwareModelRecommendation> {
    let ram_class = ram_gb
        .map(classify_mac_ram_gb)
        .unwrap_or(MacRamClass::Ram16Gb);
    let max_mb = ram_class.max_cleanup_model_mb();
    let base_lang = normalize_base_lang(dictation_language);
    let llms: Vec<&ModelDescriptor> = catalog
        .iter()
        .filter(|d| !d.engine_type.is_speech())
        .collect();
    if llms.is_empty() {
        return None;
    }

    let in_budget: Vec<&ModelDescriptor> = llms
        .iter()
        .copied()
        .filter(|d| descriptor_size_mb(d) <= max_mb)
        .collect();
    let best_any = in_budget
        .iter()
        .copied()
        .max_by_key(|d| candidate_rank_key(d));
    let best_for_lang = in_budget
        .iter()
        .copied()
        .filter(|d| supports_dictation_language(d, &base_lang))
        .max_by_key(|d| candidate_rank_key(d));

    let (chosen, language_fallback) = if let Some(model) = best_for_lang {
        let skipped_en_zh = !is_en_or_zh(&base_lang)
            && best_any.is_some_and(|a| a.id != model.id && is_en_zh_only(a));
        (model, skipped_en_zh)
    } else {
        let fallback = llms
            .iter()
            .copied()
            .filter(|d| is_multilingual(d))
            .max_by_key(|d| {
                (
                    d.recommended,
                    Reverse(descriptor_size_mb(d)),
                    candidate_rank_key(d),
                )
            })
            .or_else(|| {
                llms.iter()
                    .copied()
                    .filter(|d| !is_en_zh_only(d))
                    .max_by_key(|d| candidate_rank_key(d))
            })?;
        (fallback, true)
    };

    let lang_count = model_languages(chosen).len();
    let chosen_lists_language =
        base_lang != "auto" && supports_dictation_language(chosen, &base_lang);
    let mut reason_params = HashMap::new();
    if let Some(gb) = ram_gb {
        reason_params.insert("ramGb".to_string(), gb.to_string());
    }
    if lang_count > 0 {
        reason_params.insert("languageCount".to_string(), lang_count.to_string());
    }
    let reason_key = if base_lang != "auto" && !chosen_lists_language {
        reason_params.insert("language".to_string(), base_lang);
        "v022.hardwareModel.reasonLanguageUnlisted"
    } else if language_fallback {
        if base_lang == "auto" {
            "v022.hardwareModel.reasonLanguageFallbackAuto"
        } else {
            reason_params.insert("language".to_string(), base_lang);
            "v022.hardwareModel.reasonLanguageFallback"
        }
    } else if ram_gb.is_none() {
        if lang_count > 0 {
            "v022.hardwareModel.reasonDefault"
        } else {
            "v022.hardwareModel.reasonDefaultUnlisted"
        }
    } else {
        match ram_class {
            MacRamClass::Ram8Gb => "v022.hardwareModel.reasonCompact8Gb",
            MacRamClass::Ram16Gb => {
                if lang_count > 0 {
                    "v022.hardwareModel.reasonBalanced16Gb"
                } else {
                    "v022.hardwareModel.reasonBalanced16GbUnlisted"
                }
            }
            MacRamClass::Ram24To36Gb => "v022.hardwareModel.reasonLarge24Gb",
            MacRamClass::Ram64PlusGb => "v022.hardwareModel.reasonHeadroom64Gb",
        }
    };

    Some(HardwareModelRecommendation {
        ram_gb,
        ram_class,
        model_id: chosen.id.clone(),
        display_name: chosen.name.clone(),
        size_mb: descriptor_size_mb(chosen),
        reason_key: reason_key.to_string(),
        reason_params,
        language_fallback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CATALOG;
    use crate::managers::model::{EngineType, ModelSource, QuantFile};
    use crate::managers::model_capabilities::{CapabilityProbe, Compatibility};

    const QWEN3_2507_ID: &str =
        "unsloth/Qwen3-4B-Instruct-2507-GGUF/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
    const MINICPM5_2B_ID: &str = "openbmb/MiniCPM5-2B-GGUF/MiniCPM5-2B-Q4_K_M.gguf";

    fn synthetic_llm(
        id: &str,
        size_mb: u64,
        langs: &[&str],
        accuracy_score: f32,
        speed_score: f32,
        recommended: bool,
        recommended_rank: Option<u32>,
    ) -> ModelDescriptor {
        ModelDescriptor {
            id: id.to_string(),
            source: ModelSource::Url {
                url: "https://example.invalid/model.gguf".to_string(),
                sha256: None,
            },
            name: id.to_string(),
            maker: "Test".to_string(),
            country: "United States".to_string(),
            description: "Test LLM".to_string(),
            engine_type: EngineType::LlamaCpp,
            caps: CapabilityProbe {
                verdict: Compatibility::Compatible,
                display_name: None,
                architecture: Some("qwen3".to_string()),
                variant: None,
                languages: Some(langs.iter().map(|s| s.to_string()).collect()),
                supports_streaming: Some(true),
                supports_translation: Some(false),
                supports_language_detect: Some(false),
            },
            family: Some("qwen3".to_string()),
            files: vec![QuantFile {
                filename: "model.gguf".to_string(),
                quant: "Q4_K_M".to_string(),
                size_bytes: size_mb * BYTES_PER_MIB,
            }],
            default_quant: Some("Q4_K_M".to_string()),
            speed_score,
            accuracy_score,
            recommended_rank,
            recommended,
        }
    }

    #[test]
    fn bytes_to_ram_gb_and_classify_cover_all_four_classes_and_boundaries() {
        assert_eq!(bytes_to_ram_gb(0), 0);
        assert_eq!(bytes_to_ram_gb(8 * BYTES_PER_GIB), 8);
        assert_eq!(bytes_to_ram_gb(128 * BYTES_PER_GIB), 128);
        assert_eq!(
            bytes_to_ram_gb(36 * BYTES_PER_GIB - 100 * BYTES_PER_MIB),
            36
        );

        for (gb, expected) in [
            (0, MacRamClass::Ram8Gb),
            (8, MacRamClass::Ram8Gb),
            (12, MacRamClass::Ram8Gb),
            (13, MacRamClass::Ram16Gb),
            (16, MacRamClass::Ram16Gb),
            (23, MacRamClass::Ram16Gb),
            (24, MacRamClass::Ram24To36Gb),
            (36, MacRamClass::Ram24To36Gb),
            (48, MacRamClass::Ram24To36Gb),
            (49, MacRamClass::Ram64PlusGb),
            (64, MacRamClass::Ram64PlusGb),
            (128, MacRamClass::Ram64PlusGb),
        ] {
            assert_eq!(classify_mac_ram_gb(gb), expected, "ram_gb={gb}");
        }
    }

    #[test]
    fn recommend_cleanup_model_handles_all_four_tiers_and_unknown_ram() {
        let r8 = recommend_cleanup_model(Some(8), "en", &CATALOG).expect("8gb en");
        assert_eq!(r8.ram_class, MacRamClass::Ram8Gb);
        assert_eq!(r8.model_id, MINICPM5_2B_ID);
        assert!(!r8.language_fallback);
        assert_eq!(r8.reason_key, "v022.hardwareModel.reasonCompact8Gb");

        let r8_zh = recommend_cleanup_model(Some(8), "zh-CN", &CATALOG).expect("8gb zh");
        assert_eq!(r8_zh.model_id, MINICPM5_2B_ID);
        assert!(!r8_zh.language_fallback);

        for (ram, class, key) in [
            (
                Some(16),
                MacRamClass::Ram16Gb,
                "v022.hardwareModel.reasonBalanced16Gb",
            ),
            (
                Some(36),
                MacRamClass::Ram24To36Gb,
                "v022.hardwareModel.reasonLarge24Gb",
            ),
            (
                Some(128),
                MacRamClass::Ram64PlusGb,
                "v022.hardwareModel.reasonHeadroom64Gb",
            ),
            (
                None,
                MacRamClass::Ram16Gb,
                "v022.hardwareModel.reasonDefault",
            ),
        ] {
            let rec = recommend_cleanup_model(ram, "en", &CATALOG).expect("rec");
            assert_eq!(rec.ram_gb, ram);
            assert_eq!(rec.ram_class, class);
            assert_eq!(rec.model_id, QWEN3_2507_ID);
            assert!(!rec.language_fallback);
            assert_eq!(rec.reason_key, key);
            assert_eq!(
                rec.reason_params.get("languageCount").map(String::as_str),
                Some("10")
            );
        }

        // Dynamic languageCount for non-10-language and unlisted-language models (M1).
        let two_lang = vec![synthetic_llm(
            "en-zh-16",
            2_500,
            &["en", "zh"],
            0.95,
            0.6,
            true,
            Some(1),
        )];
        let r16_two = recommend_cleanup_model(Some(16), "en", &two_lang).unwrap();
        assert_eq!(r16_two.reason_key, "v022.hardwareModel.reasonBalanced16Gb");
        assert_eq!(
            r16_two
                .reason_params
                .get("languageCount")
                .map(String::as_str),
            Some("2")
        );

        let zero_lang = vec![synthetic_llm(
            "unlisted-16",
            2_500,
            &[],
            0.95,
            0.6,
            true,
            Some(1),
        )];
        let r16_zero = recommend_cleanup_model(Some(16), "auto", &zero_lang).unwrap();
        assert_eq!(
            r16_zero.reason_key,
            "v022.hardwareModel.reasonLanguageFallbackAuto"
        );
        assert!(!r16_zero.reason_params.contains_key("languageCount"));
    }

    #[test]
    fn recommend_cleanup_model_enforces_multilingual_guard() {
        for lang in ["fr", "de", "es", "ja"] {
            let rec = recommend_cleanup_model(Some(8), lang, &CATALOG).expect("8gb fallback");
            assert_eq!(rec.model_id, QWEN3_2507_ID, "lang={lang}");
            assert!(rec.language_fallback, "lang={lang}");
            assert_eq!(rec.reason_key, "v022.hardwareModel.reasonLanguageFallback");
            assert_eq!(
                rec.reason_params.get("language").map(String::as_str),
                Some(lang)
            );
        }
        // Unlisted language (e.g. Hindi): never falsely claim "Multilingual pick for hi".
        for ram in [Some(8), Some(16)] {
            let rec = recommend_cleanup_model(ram, "hi", &CATALOG).expect("hi unlisted");
            assert_eq!(rec.model_id, QWEN3_2507_ID);
            assert!(rec.language_fallback);
            assert_eq!(rec.reason_key, "v022.hardwareModel.reasonLanguageUnlisted");
            assert_eq!(
                rec.reason_params.get("language").map(String::as_str),
                Some("hi")
            );
        }
        let r_auto = recommend_cleanup_model(Some(8), "auto", &CATALOG).expect("8gb auto");
        assert_eq!(r_auto.model_id, QWEN3_2507_ID);
        assert!(r_auto.language_fallback);
        assert_eq!(
            r_auto.reason_key,
            "v022.hardwareModel.reasonLanguageFallbackAuto"
        );

        assert!(
            !recommend_cleanup_model(Some(16), "fr", &CATALOG)
                .unwrap()
                .language_fallback
        );

        let catalog = vec![
            synthetic_llm(
                QWEN3_2507_ID,
                2381,
                &["en", "zh", "fr", "es", "de"],
                0.92,
                0.6,
                true,
                Some(1),
            ),
            synthetic_llm("en-zh-big", 9_000, &["en", "zh"], 0.97, 0.5, false, None),
            synthetic_llm(
                "multi-xl",
                20_000,
                &["en", "zh", "fr", "es", "de"],
                0.98,
                0.4,
                false,
                None,
            ),
        ];
        assert_eq!(
            recommend_cleanup_model(Some(32), "en", &catalog)
                .unwrap()
                .model_id,
            "en-zh-big"
        );
        let r32_fr = recommend_cleanup_model(Some(32), "fr", &catalog).unwrap();
        assert_eq!(r32_fr.model_id, QWEN3_2507_ID);
        assert!(r32_fr.language_fallback);
        assert_eq!(
            r32_fr.reason_key,
            "v022.hardwareModel.reasonLanguageFallback"
        );
        assert_eq!(
            recommend_cleanup_model(Some(32), "auto", &catalog)
                .unwrap()
                .model_id,
            QWEN3_2507_ID
        );
        assert_eq!(
            recommend_cleanup_model(Some(128), "en", &catalog)
                .unwrap()
                .model_id,
            "multi-xl"
        );

        let only_en_zh = vec![synthetic_llm(
            MINICPM5_2B_ID,
            1489,
            &["en", "zh"],
            0.82,
            0.85,
            false,
            None,
        )];
        assert!(recommend_cleanup_model(Some(8), "fr", &only_en_zh).is_none());
    }

    #[test]
    fn platform_recommendation_matches_os_policy() {
        let rec = recommend_cleanup_model_for_current_platform("en", &CATALOG);
        #[cfg(target_os = "macos")]
        assert!(rec.is_some());
        #[cfg(not(target_os = "macos"))]
        assert!(rec.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn detect_mac_ram_gb_reads_live_macos_memory() {
        let ram_gb = detect_mac_ram_gb().expect("hw.memsize on macOS");
        let class = classify_mac_ram_gb(ram_gb);
        println!("detected_ram_gb={ram_gb} class={class:?}");
        assert!(ram_gb >= 1);
    }
}
